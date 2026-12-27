// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Compare the same complete RDF view as a graph page and a pack snapshot.

#[path = "support/snapshot_source.rs"]
mod fixture;

use capnp::message::{Builder, HeapAllocator};
use purrdf_capnp::{
    Limits, Membership, PackLimits, PageCompletion, PreparedSnapshot, Unpacked, graph_items,
    write_graph_page,
};
use purrdf_core::ir::TermValue;
use purrdf_core::{
    CANON_CORPUS_POLICY, CanonicalizationControl, DatasetView, RdfDataset, SparqlResult,
};
use purrdf_sparql_eval::{NativeSparqlEngine, PreparedQuery, QueryOptions};
use purrdf_testkit::bench::{Bench, BenchmarkGroup, bench_group, bench_main, black_box};
use std::convert::Infallible;
use thin_rust_alloc_probe::{CountingAllocator, CurrentThreadWindow};

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

fn prepare(data: &RdfDataset) -> PreparedSnapshot<'static> {
    PreparedSnapshot::build(
        data,
        &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None),
        PackLimits::default(),
    )
    .unwrap()
}

fn send(snapshot: &PreparedSnapshot<'_>) -> Vec<u8> {
    let mut message = Builder::new_default();
    let copied = snapshot.write(message.init_root());
    assert_eq!(copied, snapshot.bytes().len());
    capnp::serialize::write_message_to_words(&message)
}

fn graph(source: &RdfDataset) -> Vec<u8> {
    let mut message = Builder::new_default();
    write_graph_page(
        source,
        graph_items(source, Membership::Primary),
        0,
        PageCompletion::Complete,
        &mut message.init_root(),
        Limits::default(),
    )
    .unwrap();
    capnp::serialize::write_message_to_words(&message)
}

fn import(bytes: &[u8]) -> RdfDataset {
    Unpacked::open(bytes, Limits::default())
        .unwrap()
        .page()
        .unwrap()
        .import_graph(Limits::default())
        .unwrap()
}

fn query<D: DatasetView<ReadError = Infallible> + Sync>(
    data: &D,
    engine: &NativeSparqlEngine,
    plan: &PreparedQuery,
) -> Vec<Vec<Option<TermValue>>> {
    let SparqlResult::Solutions { rows, .. } = engine
        .query_prepared_view(data, plan, &[], &QueryOptions::EMPTY)
        .unwrap()
    else {
        panic!("expected SELECT")
    };
    rows
}

fn measure<T>(group: &mut BenchmarkGroup<'_>, name: &str, mut operation: impl FnMut() -> T) {
    let window = CurrentThreadWindow::open();
    let value = operation();
    let m = window.close();
    black_box(value);
    println!(
        "sample,{name},{},{},{},{}",
        m.allocations, m.requested_bytes, m.retained_bytes, m.peak_working_bytes
    );
    group.bench_function(name, |b| b.iter(&mut operation));
}

fn run(bench: &mut Bench) {
    let engine = NativeSparqlEngine::new();
    let plan = engine
        .prepare_query("SELECT * WHERE { ?s ?p ?o } ORDER BY ?s", None)
        .unwrap();
    for n in [1, 32] {
        let source = fixture::source(n).unwrap();
        let snapshot = prepare(&source);
        let bytes = send(&snapshot);
        let page = graph(&source);
        let owned = import(&page);
        let message = Unpacked::open(&bytes, Limits::default()).unwrap();
        let opened = message.snapshot(PackLimits::default()).unwrap();
        let pack = opened.view();
        // Compare every statement layer, scoped term and declaration, then the full query bag.
        assert_eq!(snapshot.bytes(), prepare(&owned).bytes());
        let answer = query(source.as_ref(), &engine, &plan);
        assert_eq!(answer.len(), n);
        assert_eq!(query(pack, &engine, &plan), answer);
        assert_eq!(query(&owned, &engine, &plan), answer);
        let mut group = bench.benchmark_group(format!("snapshot-{n}"));
        println!(
            "frames,{n},payload={},snapshot={},page={}",
            snapshot.bytes().len(),
            bytes.len(),
            page.len()
        );
        measure(&mut group, "fresh-send", || send(&prepare(&source)));
        measure(&mut group, "cached-send", || send(&snapshot));
        measure(&mut group, "page-send", || graph(&source));

        // Keep the destination allocation outside this window to isolate the Data copy.
        let mut target = Builder::new(HeapAllocator::new().first_segment_words(16_384));
        let field = target.init_root();
        let window = CurrentThreadWindow::open();
        let copied = opened.forward().write(field);
        let m = window.close();
        println!(
            "copy,{n},payload_bytes={copied},allocations={},peak={}",
            m.allocations, m.peak_working_bytes
        );

        let mut page_target = Builder::new(HeapAllocator::new().first_segment_words(16_384));
        let mut root = page_target.init_root();
        let window = CurrentThreadWindow::open();
        let receipt = write_graph_page(
            source.as_ref(),
            graph_items(source.as_ref(), Membership::Primary),
            0,
            PageCompletion::Complete,
            &mut root,
            Limits::default(),
        )
        .unwrap();
        let m = window.close();
        println!(
            "page,{n},terms={},records={},allocations={},requested={},peak={}",
            receipt.terms, receipt.records, m.allocations, m.requested_bytes, m.peak_working_bytes
        );

        measure(&mut group, "snapshot-field", || {
            purrdf_capnp::Snapshot::from_data(snapshot.bytes(), PackLimits::default()).unwrap()
        });
        measure(&mut group, "snapshot-open", || {
            let frame = Unpacked::open(&bytes, Limits::default()).unwrap();
            black_box(frame.snapshot(PackLimits::default()).unwrap());
        });
        measure(&mut group, "page-import", || import(&page));
        measure(&mut group, "snapshot-first", || {
            let frame = Unpacked::open(&bytes, Limits::default()).unwrap();
            let first = frame.snapshot(PackLimits::default()).unwrap();
            query(first.view(), &engine, &plan)
        });
        measure(&mut group, "page-first", || {
            query(&import(&page), &engine, &plan)
        });
        measure(&mut group, "snapshot-eight", || {
            for _ in 0..8 {
                black_box(query(pack, &engine, &plan));
            }
        });
        measure(&mut group, "page-eight", || {
            for _ in 0..8 {
                black_box(query(&owned, &engine, &plan));
            }
        });
        measure(&mut group, "verify", || {
            pack.verify(&mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None))
                .unwrap()
        });
        measure(&mut group, "graph-inventory", || {
            pack.named_graphs()
                .filter(|&g| pack.has_named_graph(black_box(g)))
                .count()
        });
        group.finish();
    }
}

bench_group!(suites, run);
bench_main!(suites);
