// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

// Bench targets are not public API, so the workspace `missing_docs` lint is
// not asked of their items.
#![allow(missing_docs)]

//! Fixed work of the segmented seal and the source change feed: allocations,
//! requested and retained bytes, and retired user-mode instructions.
//!
//! `cargo bench -p purrdf-core --bench source_change_counts [-- <row filter>]`
//! prints one allocation line per row, measured in process. With `--counts`
//! (Linux and `perf`), each row also runs in fresh child processes under the
//! test kit's counter protocol and prints its instruction samples. Rows:
//!
//! * `seal`: `SegmentedBuilder::seal`, which writes and certifies the image.
//! * `capture`: the first source version of a one-image stack.
//! * `removal_visibility`: an ordinary scan across three nonempty removal
//!   carriers and a newer resident reinsertion.
//! * `reifier_scan_head` and `reifier_scan_image`: one-source stack scans over
//!   distinct reifier bindings built from a shared roster of terms.
//! * `statement_target_probe` and `statement_annotation_probe`: one matching
//!   binding or annotation in a named-graph stack with three annotations per
//!   reifier and a resident head over a sealed layer. The read is opened and
//!   the graph and probe terms are bound before the window. The fixture and
//!   read owner are released after the window.
//! * `layered_<shape>_<sources>`: annotation reads over a sixteenth of the
//!   population as reifiers with up to four annotations each. The shapes are the
//!   annotations of each bound reifier (`reifier`), the reifiers one annotation
//!   predicate and object select and then all their annotations (`value`), an
//!   ordinary pattern whose predicate annotations also carry (`ordinary`), and
//!   the selected reifiers without an annotation under another predicate
//!   (`absent`). The rows are one resident head (`head`), one image (`image`),
//!   or 1, 4 or 16 images under a head; `_removals` adds removals to each source
//!   after the first. `head_<images>_removals` and `image_<images>_removals` hold
//!   the rows that remain of the stack of that many images as one source. The
//!   witness is the number of provider read requests with eight cache blocks. An
//!   `absent` row needs a population of 49, which is the least that selects a
//!   reifier.
//! * `feed_layers`: the change feed after replacing that image with one whose
//!   middle row changed.
//! * `feed_head`: the same change in a resident head.
//! * `feed_regroup`: the change feed after replacing that image with three
//!   images that partition the changed rows by subject identifier, so every carrier
//!   differs while only the middle row changed.
//! * `statistics`: `TripleDatasetBuilder::freeze` of the same rows as
//!   triples, which builds the eager statistics and reads no change feed.
//! * `identity_resident`: the first content identity of the resident freeze
//!   of the fixture, which has no eager statistics and reads every row.
//! * `identity_admitted`: the first content identity of the admitted freeze,
//!   which reads its eager statistics' record directory.
//! * `identity_delta`: the first content identity of a mutation snapshot that
//!   removes the middle quad and inserts its changed revision, over a base
//!   whose identity is already sealed.
//! * `version_fingerprint`: `SourceVersion::content_fingerprint` of the first
//!   source version of a one-image stack.
//!
//! `PURRDF_SOURCE_CHANGE_ROWS` sets the population (2048 by default). In the
//! reifier scans it counts bindings. In the source-change fixture each entry
//! contributes a quad (a triple in `statistics`), a reifier and an annotation.
//! Fixture construction, sealing of the compared images and the previous
//! version are outside every window. The counting allocator also runs in the
//! instruction samples and does the same work for every build compared.

use std::hint::black_box;
use std::ops::ControlFlow;
use std::sync::Arc;

use purrdf_core::source::SourceVisit;
use purrdf_core::{
    ContentIdentified, DatasetMut, DatasetView, GraphMatch, MutableDataset, QuadValues, RdfDataset,
    RdfDatasetBuilder, RdfLiteral, SegmentedBuildLimits, SegmentedBuilder, SegmentedLayer,
    SegmentedLayerMetadata, SegmentedReadLimits, SegmentedResidentHead, SegmentedStack,
    TermFactory, TermId, TermValue, TripleDatasetBuilder,
};
use thin_rust_alloc_probe::CountingAllocator;

#[path = "../tests/support/source_snapshot.rs"]
mod source_snapshot;

#[path = "../tests/support/layered_annotations.rs"]
mod layered_annotations;

use purrdf_testkit::bench::counter::{CountRows, CountWindow, CountWork, run_prepared_count_rows};

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

const ROWS: [&str; 15] = [
    "seal",
    "capture",
    "removal_visibility",
    "reifier_scan_head",
    "reifier_scan_image",
    "statement_target_probe",
    "statement_annotation_probe",
    "feed_layers",
    "feed_head",
    "feed_regroup",
    "statistics",
    "identity_resident",
    "identity_admitted",
    "identity_delta",
    "version_fingerprint",
];

fn limits() -> SegmentedReadLimits {
    SegmentedReadLimits::new(1 << 30, 64, 20_000_000, 1 << 34, 32)
}

fn builder(dataset: &RdfDataset) -> SegmentedBuilder {
    builder_of(dataset, |_| true)
}

/// A builder over the rows of `dataset` whose subject `keep` admits.
///
/// The construction limits are the floor of 2^20 terms, 2^28 term bytes and 2^20
/// rows, raised to the fixture's own term count, arena bytes and row count, so
/// every fixture size builds and the default size keeps its floor.
fn builder_of(dataset: &RdfDataset, keep: impl Fn(TermId) -> bool) -> SegmentedBuilder {
    let fit = |actual: usize, floor: u32| {
        u32::try_from(actual)
            .expect("fixture within the u32 construction bounds")
            .max(floor)
    };
    let limits = SegmentedBuildLimits::new(
        fit(dataset.term_count(), 1 << 20),
        fit(dataset.rdf_text_bytes(), 1 << 28),
        fit(dataset.rdf_row_count(), 1 << 20),
        4096,
        64,
    )
    .unwrap();
    let mut builder = SegmentedBuilder::new(limits).unwrap();
    for (stream, rows) in [
        dataset.quads().collect::<Vec<_>>(),
        dataset.reifier_quads().collect(),
        dataset.annotation_quads().collect(),
    ]
    .into_iter()
    .enumerate()
    {
        for row in rows {
            if !keep(row.s) {
                continue;
            }
            let mut values = vec![
                dataset.term_value(row.s),
                dataset.term_value(row.p),
                dataset.term_value(row.o),
            ];
            values.extend(row.g.map(|id| dataset.term_value(id)));
            let mut ids = Vec::new();
            builder.intern_batch(&values, |_, id| ids.push(id)).unwrap();
            let quad = purrdf_core::QuadIds {
                s: ids[0],
                p: ids[1],
                o: ids[2],
                g: ids.get(3).copied(),
            };
            match stream {
                0 => builder.push_quad(quad).unwrap(),
                1 => builder.push_reifier(quad.s, quad.o, quad.g).unwrap(),
                _ => builder.push_annotation(quad).unwrap(),
            }
        }
    }
    builder
}

fn layer(dataset: &RdfDataset) -> Arc<SegmentedLayer> {
    sealed(builder(dataset))
}

fn sealed(builder: SegmentedBuilder) -> Arc<SegmentedLayer> {
    sealed_with_metadata(builder, SegmentedLayerMetadata::default())
}

fn sealed_with_metadata(
    builder: SegmentedBuilder,
    metadata: SegmentedLayerMetadata,
) -> Arc<SegmentedLayer> {
    let image = builder.seal().unwrap();
    Arc::new(
        SegmentedLayer::new(
            Arc::new(image.provider()),
            image.receipt().clone(),
            metadata,
        )
        .unwrap(),
    )
}

fn head(dataset: Arc<RdfDataset>) -> SegmentedResidentHead {
    SegmentedResidentHead::new(dataset, SegmentedLayerMetadata::default()).unwrap()
}

fn prepare_reifier_scan(count: usize, image: bool) -> CountWork {
    const WIDTH: usize = 64;
    let mut source = RdfDatasetBuilder::new();
    let s = source.intern_iri("urn:reifier-scan:subject").unwrap();
    let p = source.intern_iri("urn:reifier-scan:predicate").unwrap();
    let triples: [_; WIDTH] = std::array::from_fn(|index| {
        let o = source
            .intern_iri(&format!("urn:reifier-scan:object:{index}"))
            .unwrap();
        source.intern_triple(s, p, o).unwrap()
    });
    let reifiers: Vec<_> = (0..WIDTH.max(count.div_ceil(WIDTH)))
        .map(|index| {
            source
                .intern_iri(&format!("urn:reifier-scan:resource:{index}"))
                .unwrap()
        })
        .collect();
    for index in 0..count {
        let reifier = index % reifiers.len();
        let triple = (index / reifiers.len() + reifier % WIDTH) % WIDTH;
        source
            .push_reifier(reifiers[reifier], triples[triple])
            .unwrap();
    }
    let dataset = source.freeze().unwrap();
    let mut stack = SegmentedStack::default();
    if image {
        stack.publish(vec![layer(&dataset)], limits()).unwrap();
    } else {
        stack.set_head(Some(head(dataset)));
    }
    let snapshot = stack.snapshot().unwrap();
    Box::new(move || {
        let query = snapshot.query(limits()).unwrap();
        let emitted = black_box(query.reifier_quads().count());
        query.check_ready().unwrap();
        assert_eq!(emitted, count);
        u64::try_from(emitted).unwrap()
    })
}

fn run_statement_probe(count: usize, annotation: bool, window: &CountWindow<'_>) -> (u64, String) {
    assert!(count >= 2, "statement probe needs two nonempty layers");
    let graph_value = TermValue::iri("urn:statement-probe:graph");
    let subject = TermValue::iri("urn:statement-probe:subject");
    let predicate = TermValue::iri("urn:statement-probe:predicate");
    let annotations: [_; 3] =
        std::array::from_fn(|index| TermValue::iri(format!("urn:statement-probe:note:{index}")));
    let object = |index| TermValue::iri(format!("urn:statement-probe:object:{index}"));
    let build = |indices: std::ops::Range<usize>| {
        let mut rows = RdfDatasetBuilder::new();
        let graph = rows.intern_value(&graph_value).unwrap();
        let s = rows.intern_value(&subject).unwrap();
        let p = rows.intern_value(&predicate).unwrap();
        let notes = annotations
            .each_ref()
            .map(|value| rows.intern_value(value).unwrap());
        for index in indices {
            let o = rows.intern_value(&object(index)).unwrap();
            let triple = rows.intern_triple(s, p, o).unwrap();
            let reifier = rows
                .intern_iri(&format!("urn:statement-probe:reifier:{index}"))
                .unwrap();
            rows.push_reifier_in_graph(reifier, triple, Some(graph))
                .unwrap();
            for note in notes {
                rows.push_annotation_in_graph(reifier, note, o, Some(graph))
                    .unwrap();
            }
            rows.push_quad(reifier, notes[0], s, Some(graph)).unwrap();
        }
        rows.freeze().unwrap()
    };
    let mut stack = SegmentedStack::default();
    let split = count / 2;
    stack
        .publish(vec![layer(&build(0..split))], limits())
        .unwrap();
    stack.set_head(Some(head(build(split..count))));
    let snapshot = stack.snapshot().unwrap();
    let chosen = object(split - 1);
    let target = TermValue::Triple {
        s: subject.into(),
        p: predicate.into(),
        o: chosen.clone().into(),
    };
    let [note, ..] = annotations;
    let query = snapshot.query(limits()).unwrap();
    let id = |value| query.term_id_by_value(value).unwrap().unwrap();
    let graph = GraphMatch::Named(id(&graph_value));
    let predicate = annotation.then(|| id(&note));
    let key = if annotation { id(&chosen) } else { id(&target) };
    window(Box::new(|| {
        let emitted = if let Some(predicate) = predicate {
            query
                .annotation_quads_for_pattern(Some(predicate), Some(key), graph)
                .count()
        } else {
            query.reifier_quads_for_target(key, graph).count()
        };
        query.check_ready().unwrap();
        assert_eq!(emitted, 1);
        black_box(1)
    }))
}

/// The variants of the `layered_` rows after the shape name.
const LAYERED: [&str; 14] = [
    "head",
    "image",
    "1",
    "4",
    "16",
    "head_1_removals",
    "image_1_removals",
    "head_4_removals",
    "image_4_removals",
    "head_16_removals",
    "image_16_removals",
    "1_removals",
    "4_removals",
    "16_removals",
];

fn layered_name(shape: layered_annotations::Shape, variant: &str) -> String {
    format!("layered_{shape:?}_{variant}").to_lowercase()
}

/// The `layered_` row `row`, or `None` for another row.
fn run_layered(row: &str, count: usize, window: &CountWindow<'_>) -> Option<(u64, String)> {
    use layered_annotations::{SHAPES, effective, read, resident, sealed, sources, stack};
    use purrdf_core::{FallibleDatasetView as _, ViewOperationStatus};

    let (shape, variant) = SHAPES
        .into_iter()
        .flat_map(|shape| LAYERED.map(|variant| (shape, variant)))
        .find(|&(shape, variant)| layered_name(shape, variant) == row)?;
    let limits = SegmentedReadLimits::new(1 << 30, 8, 200_000_000, 1 << 40, 32);
    let reifiers = count.div_ceil(16);
    assert!(
        shape != layered_annotations::Shape::Absent || reifiers >= 4,
        "an absent row needs 49 rows: the fourth reifier is the first it selects"
    );
    let (variant, removals) = variant
        .strip_suffix("_removals")
        .map_or((variant, false), |rest| (rest, true));
    // A single source holds the effective rows of the chronicle of its depth.
    // Without removals those rows are the same at every depth.
    let (carrier, depth) = variant.split_once('_').unwrap_or((variant, variant));
    let sealed_layers = depth.parse().unwrap_or(16);
    let chronicle = sources(sealed_layers, reifiers, removals);
    let rows = effective(&chronicle);
    let rows = rows.each_ref().map(Vec::as_slice);
    let stack = match carrier {
        "head" => {
            let mut stack = SegmentedStack::default();
            stack.set_head(Some(head(resident(rows))));
            stack
        }
        "image" => {
            let mut stack = SegmentedStack::default();
            let layer = sealed(rows, SegmentedLayerMetadata::default());
            stack.publish(vec![layer], limits).unwrap();
            stack
        }
        _ => stack(&chronicle, limits),
    };
    let snapshot = stack.snapshot().unwrap();
    Some(window(Box::new(|| {
        let query = snapshot.query(limits).unwrap();
        assert_ne!(black_box(read(&query, shape, reifiers)).len(), 0);
        let ViewOperationStatus::Ready { evidence } = query.operation_status() else {
            panic!("the read completes");
        };
        evidence.request_count() as u64
    })))
}

fn run_row(row: &str, count: usize, window: &CountWindow<'_>) -> (u64, String) {
    if let Some(layered) = run_layered(row, count, window) {
        return layered;
    }
    match row {
        "statement_target_probe" | "statement_annotation_probe" => {
            run_statement_probe(count, row == "statement_annotation_probe", window)
        }
        _ => window(prepare_unanchored(row, count)),
    }
}

fn prepare_unanchored(row: &str, count: usize) -> CountWork {
    match row {
        "reifier_scan_head" => return prepare_reifier_scan(count, false),
        "reifier_scan_image" => return prepare_reifier_scan(count, true),
        _ => {}
    }
    let original = source_snapshot::dataset(count, false, false);
    let changed = source_snapshot::dataset(count, true, false);
    match row {
        "seal" => {
            let builder = builder(&original);
            Box::new(move || black_box(builder.seal().unwrap()).bytes().len() as u64)
        }
        "capture" => {
            let mut stack = SegmentedStack::default();
            stack.publish(vec![layer(&original)], limits()).unwrap();
            let snapshot = stack.snapshot().unwrap();
            Box::new(move || {
                let query = snapshot.query(limits()).unwrap();
                let version = black_box(query.source_version().unwrap().unwrap());
                u64::try_from(version.statement_count()).unwrap()
            })
        }
        "removal_visibility" => {
            let restored = source_snapshot::dataset(1, false, false);
            let other_revision = source_snapshot::dataset(1, true, false);
            let mut layers = vec![layer(&original)];
            for removed in [Arc::clone(&restored), other_revision, Arc::clone(&restored)] {
                let metadata = SegmentedLayerMetadata::new(Some(removed), None).unwrap();
                layers.push(sealed_with_metadata(
                    builder_of(&original, |_| false),
                    metadata,
                ));
            }
            let mut stack = SegmentedStack::default();
            stack.publish(layers, limits()).unwrap();
            stack.set_head(Some(head(restored)));
            let snapshot = stack.snapshot().unwrap();
            Box::new(move || {
                let query = snapshot.query(limits()).unwrap();
                let visible = black_box(query.quads().count());
                query.check_ready().unwrap();
                u64::try_from(visible).unwrap()
            })
        }
        "identity_resident" => {
            let dataset = source_snapshot::dataset(count, false, false);
            Box::new(move || first_byte(&dataset.content_identity().unwrap()))
        }
        "identity_admitted" => {
            let builder = source_snapshot::builder(count, false, false);
            let mut admission = purrdf_lex::allocation::Resident;
            let bytes = builder.native_buffer_bytes().unwrap();
            let dataset = builder
                .freeze_with_memory(&mut purrdf_lex::allocation::Memory::resume(
                    &mut admission,
                    bytes,
                ))
                .unwrap();
            Box::new(move || first_byte(&dataset.content_identity().unwrap()))
        }
        "identity_delta" => {
            let base = source_snapshot::dataset(count, false, false);
            base.content_identity().unwrap();
            let changed = source_snapshot::dataset(count, true, false);
            let middle = |dataset: &RdfDataset| {
                let row = dataset
                    .quads()
                    .find(|row| {
                        dataset.term_value(row.s)
                            == TermValue::iri(format!("urn:source:{}", count / 2))
                    })
                    .unwrap();
                QuadValues {
                    s: dataset.term_value(row.s),
                    p: dataset.term_value(row.p),
                    o: dataset.term_value(row.o),
                    g: row.g.map(|id| dataset.term_value(id)),
                }
            };
            let mut mutation = MutableDataset::new(Arc::clone(&base));
            assert!(mutation.remove(&middle(&base)));
            assert!(mutation.insert(middle(&changed)).unwrap());
            let view = mutation.snapshot_view().unwrap();
            Box::new(move || first_byte(&view.content_identity().unwrap()))
        }
        "version_fingerprint" => {
            let mut stack = SegmentedStack::default();
            stack.publish(vec![layer(&original)], limits()).unwrap();
            let version = stack
                .snapshot()
                .unwrap()
                .query(limits())
                .unwrap()
                .source_version()
                .unwrap()
                .unwrap();
            Box::new(move || u64::from(black_box(version.content_fingerprint())[0]))
        }
        "statistics" => {
            let builder = triples(count);
            Box::new(move || u64::try_from(black_box(builder.freeze().unwrap()).len()).unwrap())
        }
        "feed_layers" | "feed_head" | "feed_regroup" => {
            let mut stack = SegmentedStack::default();
            if row == "feed_head" {
                stack.set_head(Some(head(original)));
            } else {
                stack.publish(vec![layer(&original)], limits()).unwrap();
            }
            let previous = stack
                .snapshot()
                .unwrap()
                .query(limits())
                .unwrap()
                .source_version()
                .unwrap()
                .unwrap();
            match row {
                "feed_head" => stack.set_head(Some(head(changed))),
                "feed_layers" => stack.publish(vec![layer(&changed)], limits()).unwrap(),
                _ => stack
                    .publish(
                        (0..3)
                            .map(|part| {
                                sealed(builder_of(&changed, |subject| subject.index() % 3 == part))
                            })
                            .collect(),
                        limits(),
                    )
                    .unwrap(),
            }
            let snapshot = stack.snapshot().unwrap();
            Box::new(move || {
                let query = snapshot.query(limits()).unwrap();
                let mut emitted = 0_u64;
                let observed = query
                    .visit_source_changes(&previous, |_, _, _| {
                        emitted += 1;
                        ControlFlow::<()>::Continue(())
                    })
                    .unwrap();
                let SourceVisit::Complete { version, .. } = observed else {
                    panic!("the change feed completes");
                };
                black_box(version);
                emitted
            })
        }
        _ => panic!("unknown row {row}"),
    }
}

/// A witness that depends on the whole identity.
fn first_byte(identity: &purrdf_hash::hex::Digest32) -> u64 {
    u64::from(black_box(identity.as_bytes())[0])
}

/// The `statistics` fixture: the source rows as triples, reifiers and
/// annotations in a compact builder, which is frozen in the window.
fn triples(count: usize) -> TripleDatasetBuilder {
    let mut builder = TripleDatasetBuilder::default();
    let p = builder.intern_iri("urn:source:predicate").unwrap();
    let annotation = builder.intern_iri("urn:source:annotation").unwrap();
    for index in 0..count {
        let subject = builder.intern_iri(&format!("urn:source:{index}")).unwrap();
        let reifier = builder
            .intern_iri(&format!("urn:source:reifier:{index}"))
            .unwrap();
        let object = builder
            .intern_literal(RdfLiteral::simple(format!("row {index} revision 0")))
            .unwrap();
        let note = builder
            .intern_literal(RdfLiteral::simple(format!("note {index} revision 0")))
            .unwrap();
        builder.push_triple(subject, p, object).unwrap();
        let triple = builder.intern_triple(subject, p, object).unwrap();
        builder.push_reifier(reifier, triple).unwrap();
        builder.push_annotation(reifier, annotation, note).unwrap();
    }
    builder
}

/// Run this target's rows through the shared count runner.
fn main() {
    let layered: Vec<_> = layered_annotations::SHAPES
        .into_iter()
        .flat_map(|shape| LAYERED.map(|variant| layered_name(shape, variant)))
        .collect();
    let rows: Vec<_> = ROWS
        .into_iter()
        .chain(layered.iter().map(String::as_str))
        .collect();
    let spec = CountRows {
        bench: "source_change_counts",
        rows: &rows,
        size: ("PURRDF_SOURCE_CHANGE_ROWS", 2048),
        samples: "PURRDF_SOURCE_CHANGE_COUNT_SAMPLES",
    };
    run_prepared_count_rows(&spec, &run_row, &|work| {
        thin_rust_alloc_probe::whole_process_report(work)
    });
}
