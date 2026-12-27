// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Measure graph pages at matching serialization and materialization boundaries.

use std::sync::Arc;

use capnp::message::{Builder, HeapAllocator};
use purrdf_capnp::{
    GraphKind, Limits, Membership, OwnedPagePayload, PageCompletion, Unpacked, graph_items,
    results_capnp, write_graph_page,
};
use purrdf_core::ir::{RdfDataset, RdfDatasetBuilder, TermRef};
use purrdf_core::{RdfLiteral, datatype::XSD_INTEGER};
use purrdf_testkit::bench::{Bench, bench_group, bench_main, black_box};
use thin_rust_alloc_probe::{CountingAllocator, CurrentThreadWindow, Measurement};

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

#[derive(Clone, Copy)]
enum Workload {
    One,
    Distinct,
    Predicate,
    Literal,
    Nested,
}

impl Workload {
    const ALL: [Self; 5] = [
        Self::One,
        Self::Distinct,
        Self::Predicate,
        Self::Literal,
        Self::Nested,
    ];

    const fn label(self) -> &'static str {
        match self {
            Self::One => "one-row",
            Self::Distinct => "all-distinct",
            Self::Predicate => "repeated-predicate",
            Self::Literal => "repeated-literal",
            Self::Nested => "nested-triple",
        }
    }

    const fn iri_only(self) -> bool {
        matches!(self, Self::One | Self::Distinct | Self::Predicate)
    }

    fn dataset(self) -> Arc<RdfDataset> {
        let mut data = RdfDatasetBuilder::new();
        let count = if matches!(self, Self::One) { 1 } else { 32 };
        let predicate = data.intern_iri("https://example.org/predicate").unwrap();
        let nested = if matches!(self, Self::Nested) {
            let s = data.intern_iri("https://example.org/quotation").unwrap();
            let mut o = data
                .intern_literal(RdfLiteral::typed("007", XSD_INTEGER))
                .unwrap();
            for _ in 0..5 {
                o = data.intern_triple(s, predicate, o).unwrap();
            }
            Some(o)
        } else {
            None
        };
        for index in 0..count {
            let s = data
                .intern_iri(&format!("https://example.org/subject/{index:02}"))
                .unwrap();
            let p = if matches!(self, Self::Distinct | Self::Literal) {
                data.intern_iri(&format!("https://example.org/predicate/{index:02}"))
                    .unwrap()
            } else {
                predicate
            };
            let o = match self {
                Self::Literal => data
                    .intern_literal(RdfLiteral::typed("007", XSD_INTEGER))
                    .unwrap(),
                Self::Nested => nested.expect("nested fixture has a root"),
                _ => data
                    .intern_iri(&format!("https://example.org/object/{index:02}"))
                    .unwrap(),
            };
            data.push_quad(s, p, o, None).unwrap();
        }
        data.freeze().unwrap()
    }
}

fn write(source: &RdfDataset, target: &mut results_capnp::page::Builder<'_>) {
    write_graph_page(
        source,
        graph_items(source, Membership::Primary),
        0,
        PageCompletion::Complete,
        target,
        Limits::default(),
    )
    .unwrap();
}

fn encode(source: &RdfDataset) -> Vec<u8> {
    let mut message = Builder::new_default();
    write(source, &mut message.init_root());
    capnp::serialize::write_message_to_words(&message)
}

// A fixture-only layout control with no interning, RDF validation or admission.
fn write_occurrences(source: &RdfDataset, target: &mut results_capnp::page::Builder<'_>) {
    let rows = u32::try_from(source.quad_count()).unwrap();
    let mut terms = target.reborrow().init_terms(3 * rows);
    for (index, row) in source.quads().enumerate() {
        let start = 3 * u32::try_from(index).unwrap();
        for (offset, id) in [row.s, row.p, row.o].into_iter().enumerate() {
            let TermRef::Iri(iri) = source.resolve(id) else {
                panic!("the layout control accepts only the IRI fixture");
            };
            terms
                .reborrow()
                .get(start + u32::try_from(offset).unwrap())
                .set_iri(iri);
        }
    }
    let mut graph = target.reborrow().init_graph(rows);
    for index in 0..rows {
        let start = index * 3 + 1;
        let mut statement = graph.reborrow().get(index).init_asserted();
        statement.set_subject(start);
        statement.set_predicate(start + 1);
        statement.set_object(start + 2);
    }
    target.reborrow().init_completion().set_complete(());
    target.set_version(purrdf_capnp::VERSION);
}

fn occurrence_frame(source: &RdfDataset) -> Vec<u8> {
    let mut message = Builder::new_default();
    write_occurrences(source, &mut message.init_root());
    capnp::serialize::write_message_to_words(&message)
}

fn verify_fixture(source: &RdfDataset, bytes: &[u8]) {
    let limits = Limits::default();
    let message = Unpacked::open(bytes, limits).unwrap();
    let page = message.page().unwrap().materialize(limits).unwrap();
    let OwnedPagePayload::Graph(rows) = page.payload() else {
        panic!("expected graph records");
    };
    assert_eq!(rows.len(), source.quad_count());
    for (row, expected) in rows.iter().zip(source.quads()) {
        assert_eq!(row.membership, Membership::Primary);
        let GraphKind::Asserted(quad) = row.kind else {
            panic!("expected assertions");
        };
        assert!(quad.g.is_none() && expected.g.is_none());
        for (wire, native) in [quad.s, quad.p, quad.o]
            .into_iter()
            .zip([expected.s, expected.p, expected.o])
        {
            assert_eq!(page.terms().term_value(wire), source.term_value(native));
        }
    }
}

fn report(
    out: &mut impl std::io::Write,
    label: &str,
    phase: &str,
    bytes: usize,
    value: Measurement,
) {
    writeln!(
        out,
        "{label},{phase},{bytes},{},{},{},{}",
        value.allocations, value.requested_bytes, value.peak_working_bytes, value.retained_bytes
    )
    .unwrap();
}

fn allocation_sample(label: &str, source: &RdfDataset, iri_only: bool) {
    let mut message = Builder::new(HeapAllocator::new().first_segment_words(16_384));
    let mut target = message.init_root();
    let window = CurrentThreadWindow::open();
    write(source, &mut target);
    let write = window.close();
    let frame = capnp::serialize::write_message_to_words(&message);
    let message = Unpacked::open(&frame, Limits::default()).unwrap();
    let page = message.page().unwrap();
    let window = CurrentThreadWindow::open();
    for raw in 1..=page.terms().len() {
        let id = purrdf_capnp::WireRef::new(raw).unwrap();
        black_box(page.terms().term(id).unwrap());
    }
    let inspect = window.close();
    let window = CurrentThreadWindow::open();
    let result = page.materialize(Limits::default()).unwrap();
    let own = window.close();
    black_box(&result);
    let mut out = std::io::stdout().lock();
    report(&mut out, label, "write", frame.len(), write);
    report(&mut out, label, "borrow", frame.len(), inspect);
    report(&mut out, label, "materialize", frame.len(), own);
    if iri_only {
        let mut control = Builder::new(HeapAllocator::new().first_segment_words(16_384));
        let mut target = control.init_root();
        let window = CurrentThreadWindow::open();
        write_occurrences(source, &mut target);
        let layout = window.close();
        let bytes = capnp::serialize::write_message_to_words(&control).len();
        report(&mut out, label, "occurrence-layout", bytes, layout);
    }
}

fn measurements(bench: &mut Bench) {
    let mut group = bench.benchmark_group("capnp-result-page");
    for workload in Workload::ALL {
        let label = workload.label();
        let source = workload.dataset();
        let frame = encode(&source);
        verify_fixture(&source, &frame);
        if workload.iri_only() {
            verify_fixture(&source, &occurrence_frame(&source));
        }
        allocation_sample(label, &source, workload.iri_only());
        group.bench_with_input(format!("{label}/encode"), source.as_ref(), |b, source| {
            b.iter(|| black_box(encode(black_box(source))));
        });
        group.bench_with_input(format!("{label}/decode"), &frame, |b, frame| {
            b.iter(|| {
                let message = Unpacked::open(black_box(frame), Limits::default()).unwrap();
                black_box(
                    message
                        .page()
                        .unwrap()
                        .materialize(Limits::default())
                        .unwrap(),
                )
            });
        });
        if workload.iri_only() {
            group.bench_with_input(
                format!("{label}/occurrence-layout"),
                source.as_ref(),
                |b, source| {
                    b.iter(|| black_box(occurrence_frame(black_box(source))));
                },
            );
        }
    }
    group.finish();
}

fn sweep_dataset(rows: usize, objects: usize) -> Arc<RdfDataset> {
    let mut dataset = RdfDatasetBuilder::new();
    let predicate = dataset.intern_iri("https://example.org/predicate").unwrap();
    for index in 0..rows {
        let subject = dataset
            .intern_iri(&format!("https://example.org/subject/{index:02}"))
            .unwrap();
        let object = dataset
            .intern_iri(&format!(
                "https://example.org/object/{:02}",
                index % objects
            ))
            .unwrap();
        dataset.push_quad(subject, predicate, object, None).unwrap();
    }
    dataset.freeze().unwrap()
}

fn sweep(bench: &mut Bench) {
    let mut group = bench.benchmark_group("capnp-result-page-crossover");
    for (rows, objects) in [(1, 1), (2, 2), (4, 4), (8, 1), (16, 4), (32, 4)] {
        let label = format!("{rows}-rows-{objects}-objects");
        let source = sweep_dataset(rows, objects);
        verify_fixture(&source, &encode(&source));
        verify_fixture(&source, &occurrence_frame(&source));
        allocation_sample(&label, &source, true);
        group.bench_with_input(format!("{label}/shared"), source.as_ref(), |b, source| {
            b.iter(|| black_box(encode(black_box(source))));
        });
        group.bench_with_input(
            format!("{label}/occurrence-layout"),
            source.as_ref(),
            |b, source| {
                b.iter(|| black_box(occurrence_frame(black_box(source))));
            },
        );
    }
    group.finish();
}

bench_group!(suites, measurements, sweep);
bench_main!(suites);
