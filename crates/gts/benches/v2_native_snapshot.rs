// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Page division and graph-scoped access costs for the registry's skewed graph workload.

use core::num::NonZeroU64;
use std::io;

use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
use purrdf_gts::v2::snapshot::native::{
    NativeAnswerGrade, NativeGraphScope, NativeManifest, NativePacking, NativePattern,
    NativeTermKey, QuadOrder, ShardBound, ShardInput,
};
use purrdf_gts::v2::snapshot::{
    BootstrapRead, DerivationScope, ProjectionVariant, SelectedSnapshot, SnapshotBinding,
    SnapshotBounds, SnapshotOffer, SnapshotProjection, SnapshotRangeInput, SnapshotReader,
    SnapshotWriter, check_derivation,
};
use purrdf_gts::v2::{
    Line, RdfFold, ReadCapacity, ReadGraph, SegmentWriter, SignatureInputs, Term, read,
};
use purrdf_testkit::bench::{Bench, BenchmarkId, bench_group, bench_main, black_box};
use thin_rust_alloc_probe::{CountingAllocator, CurrentThreadWindow};

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

const QUADS: usize = 32_768;
const BOUNDS: SnapshotBounds = SnapshotBounds {
    blocks: 100_000,
    requests: 100_000,
    physical: 64 << 20,
    decoded: 64 << 20,
    per_request: 65_536,
    range_output: 65_536,
    per_encoded_frame: 65_536,
    per_frame: 65_536,
};

fn projection() -> SnapshotProjection {
    let mut fold = RdfFold::default();
    let [g0, g1, p0, p1, o0, o1] = ["g0", "g1", "p0", "p1", "o0", "o1"].map(|name| {
        fold.intern_term(Term::Iri(format!("https://example.org/{name}").into()))
            .unwrap()
    });
    let graphs = [g0, g1];
    let predicates = [p0, p1];
    let objects = [o0, o1];
    for i in 0..QUADS {
        let g = i / (QUADS / 2);
        let p = if i == QUADS - 1 { p0 } else { predicates[g] };
        let o = if i == 0 { o1 } else { objects[g] };
        let s = fold
            .intern_term(Term::Iri(format!("https://example.org/s{i:05}").into()))
            .unwrap();
        fold.add_line(Line::Quad([s, p, o], Some(graphs[g])))
            .unwrap();
    }
    let result = project(&fold);
    assert_eq!(result.quad_count(), QUADS);
    result
}

fn project(fold: &RdfFold) -> SnapshotProjection {
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_rdf(fold).unwrap();
    let state = writer.add_commit().unwrap();
    let source = writer.into_inner();
    let ReadGraph::Second(graph) = read(&source, ReadCapacity::default()).unwrap() else {
        panic!("expected a registry source")
    };
    graph
        .snapshot_projection(
            state,
            ProjectionVariant::Visible,
            Limit::new(1 << 25),
            &mut LabellingCapacity::new(1 << 25, 1 << 28),
        )
        .unwrap()
}

fn reader(bytes: &[u8]) -> SnapshotReader<impl SnapshotRangeInput + '_> {
    SnapshotReader::new(
        bytes.len() as u64,
        BOUNDS,
        |start, dest: &mut [u8]| -> io::Result<_> {
            let start = usize::try_from(start).unwrap();
            dest.copy_from_slice(&bytes[start..start + dest.len()]);
            Ok(Some(dest.len()))
        },
    )
}

fn graph_queries(bench: &mut Bench) {
    let source = projection();
    let keys = SignatureInputs::new(vec![], vec![]);
    let mut group = bench.benchmark_group("gts_v2_native_graph_query");
    for (additional, families) in [
        (&[][..], &[0, 1, 2, 3, 4, 5][..]),
        (
            &[QuadOrder::Gpos, QuadOrder::Gosp][..],
            &[0, 1, 2, 3, 4, 5, 9, 10][..],
        ),
    ] {
        let orders = families.len() - 2;
        for page_records in [32, 256] {
            let packing = NativePacking {
                page_records,
                target_bytes: 65_536,
                fanout: 16,
                inline: false,
            };
            let window = CurrentThreadWindow::open();
            let mut writer = SnapshotWriter::new(Vec::new(), 0, 65_536).unwrap();
            let layout = writer
                .write_native_layout(&source, packing, additional)
                .unwrap();
            let layout_bytes = writer.position();
            let writer_cost = window.close();
            let (file, pin) = writer
                .publish(&[SnapshotOffer {
                    binding: SnapshotBinding {
                        variant: source.variant(),
                        state: *source.state(),
                        manifest: layout,
                        authority: None,
                    },
                    dataset: *source.dataset_digest(),
                    position: (0, 1),
                }])
                .unwrap();
            println!(
                "orders={orders} page_records={page_records} layout_bytes={layout_bytes} publication_bytes={} write_{writer_cost}",
                file.len()
            );
            let mut setup = reader(&file);
            let catalog = setup.open(BootstrapRead::Exact, Some(pin)).unwrap();
            let selected = setup.select(&catalog, None).unwrap().unwrap();
            let native = NativeManifest::open(&selected).unwrap();
            let binding = SelectedSnapshot {
                scope: DerivationScope {
                    history: [7; 32],
                    projection: ProjectionVariant::Visible,
                    layout_revision: 1,
                    families,
                },
                state: *source.state(),
                manifest: layout.digest,
                dataset: *source.dataset_digest(),
                quad_count: QUADS as u64,
            };
            let reconstruction = native.reconstruct(&mut setup, binding, &source).unwrap();
            let trust = check_derivation(
                binding,
                Some(selected.manifest().payload()),
                4096,
                None,
                &keys,
                &[],
                Some(&reconstruction),
            )
            .unwrap();
            let accepted = trust.accepted().unwrap();
            let dictionary = native.dictionary(&accepted).unwrap();
            let [g0, g1, p0, p1, o0, o1] = ["g0", "g1", "p0", "p1", "o0", "o1"].map(|name| {
                let iri = format!("https://example.org/{name}");
                let lookup = dictionary
                    .term_rank(&mut setup, NativeTermKey::Iri(&iri))
                    .unwrap();
                assert_eq!(lookup.grade, NativeAnswerGrade::Exact);
                NonZeroU64::new(lookup.rows[0]).unwrap()
            });
            // All but one row in g1 has p1 and each binds the same object.
            // The other subject supplies the one p0 witness for that object.
            if page_records == 256 && additional.is_empty() {
                use purrdf_gts::v2::snapshot::native::compound::{
                    Count, Limits, Pattern, Scan, Slot, Step, evaluate,
                };
                let pattern = |name, predicate| Pattern {
                    source: (&accepted).into(),
                    slots: [
                        Slot::Variable(name),
                        Slot::Term(predicate),
                        Slot::Variable("o"),
                        Slot::Term(g1),
                    ],
                };
                let outer = pattern("s", p1);
                let inner = pattern("other", p0);
                for (name, step) in [
                    ("join", Step::Join(inner)),
                    ("bind", Step::Bind(inner)),
                    ("subject", Step::Join(outer)),
                ] {
                    let run = || {
                        let mut ranges = reader(&file);
                        let rows = evaluate(
                            outer,
                            &[step],
                            Limits {
                                rows: QUADS,
                                scans: QUADS,
                                pairs: QUADS,
                            },
                            |_, request| {
                                native
                                    .scan(
                                        &mut ranges,
                                        &accepted,
                                        native.preferred_order(request),
                                        request,
                                        QUADS,
                                    )
                                    .map(Scan::Native)
                            },
                        )
                        .unwrap();
                        (rows, ranges.traffic())
                    };
                    let window = CurrentThreadWindow::open();
                    let (rows, work) = run();
                    let cost = window.close();
                    assert_eq!(rows.count(), Count::Exact(QUADS / 2 - 1));
                    assert_eq!(rows.scans().len(), 2);
                    println!(
                        "plan={name} scans={} requests={} physical={} decoded={} rows={} pairs={} {cost}",
                        rows.scans().len(),
                        work.requests,
                        work.physical,
                        work.decoded,
                        rows.rows().len(),
                        rows.candidate_pairs()
                    );
                    group.bench_function(BenchmarkId::new("repeated", name), |b| {
                        b.iter(|| black_box(run()));
                    });
                }
            }
            for (name, graph, slots, hits) in [
                ("gp_absent", g0, [None, Some(p1), None], 0),
                ("gp_one", g1, [None, Some(p0), None], 1),
                ("gp_many", g0, [None, Some(p0), None], QUADS / 2),
                ("go_absent", g1, [None, None, Some(o0)], 0),
                ("go_one", g0, [None, None, Some(o1)], 1),
            ] {
                let pattern = NativePattern {
                    slots,
                    graph: NativeGraphScope::Named(graph),
                };
                let order = native.preferred_order(pattern);
                let scan = || {
                    let mut ranges = reader(&file);
                    let answer = native
                        .scan(&mut ranges, &accepted, order, pattern, QUADS)
                        .unwrap();
                    (answer, ranges.traffic())
                };
                let window = CurrentThreadWindow::open();
                let (answer, work) = scan();
                let cost = window.close();
                assert_eq!(answer.rows.len(), hits);
                assert_eq!(
                    answer.grade,
                    if hits == 0 {
                        NativeAnswerGrade::Absent
                    } else {
                        NativeAnswerGrade::Exact
                    }
                );
                println!(
                    "orders={orders} page_records={page_records} pattern={name} order={order:?} ranges={} transferred={} decoded={} rows={hits} output_bytes={} {cost}",
                    work.requests,
                    work.physical,
                    work.decoded,
                    size_of_val(answer.rows.as_slice())
                );
                group.bench_function(
                    BenchmarkId::new(name, format!("{orders}/{page_records}")),
                    |b| b.iter(|| black_box(scan())),
                );
            }
        }
    }
    group.finish();
}

/// Hold the selected source and caller-owned membership slice outside the measured
/// window. The sink retains no emitted bytes, isolating the writer's actual workspace.
fn shard_inventory(bench: &mut Bench) {
    let mut fold = RdfFold::default();
    for n in 0..16 {
        let name = fold
            .intern_term(Term::Iri(format!("https://example.org/g{n:02}").into()))
            .unwrap();
        fold.add_line(Line::EmptyGraph(name)).unwrap();
    }
    let source = project(&fold);
    let mut member_writer = SnapshotWriter::new(Vec::new(), 0, 4096).unwrap();
    let manifest = member_writer
        .write_native_layout(&source, NativePacking::default(), &[])
        .unwrap();
    let (wire, pin) = member_writer
        .publish(&[SnapshotOffer {
            binding: SnapshotBinding {
                state: *source.state(),
                variant: source.variant(),
                manifest,
                authority: None,
            },
            dataset: *source.dataset_digest(),
            position: (0, 1),
        }])
        .unwrap();
    let mut setup = reader(&wire);
    let catalog = setup.open(BootstrapRead::Exact, Some(pin)).unwrap();
    let member = setup.select(&catalog, None).unwrap().unwrap();
    let packing = NativePacking {
        page_records: 4,
        fanout: 4,
        target_bytes: 4096,
        inline: false,
    };
    let mut group = bench.benchmark_group("gts_v2_shard_inventory");
    for count in [64_u64, 4096] {
        let inputs: Vec<_> = (0..count)
            .map(|n| ShardInput {
                source: &source,
                selected: &member,
                blank_map: &[],
                upper: if n + 1 == count {
                    ShardBound::End
                } else {
                    ShardBound::Key([1, 1 + n / 256, 1 + (n / 16) % 16, n % 16])
                },
            })
            .collect();
        let write = || {
            let mut writer = SnapshotWriter::new(io::sink(), 0, 4096).unwrap();
            writer
                .write_shard_set(&source, QuadOrder::Spog, &inputs, packing)
                .unwrap();
            writer.position()
        };
        let window = CurrentThreadWindow::open();
        let output = write();
        let cost = window.close();
        println!(
            "members={count} caller_input_bytes={} output_bytes={output} {cost}",
            size_of_val(inputs.as_slice())
        );
        group.bench_function(BenchmarkId::new("write", count), |b| {
            b.iter(|| black_box(write()));
        });
    }
    group.finish();
}

bench_group!(benches, graph_queries, shard_inventory);
bench_main!(benches);
