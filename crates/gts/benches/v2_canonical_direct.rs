// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Peak memory and allocations of the direct canonical writer against the
//! write, read and compact path, on a log-shaped and a quad-heavy fold.
//!
//! Report-only. Peak bytes and allocation counts are exact for a given build;
//! wall-clock times are printed for orientation and are not claims under host
//! load. The row count comes from `PURRDF_BENCH_ROWS` (default 100,000).

use std::borrow::Cow;
use std::time::Instant;

use purrdf_alloc_probe::{CountingAllocator, CurrentThreadWindow};
use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
use purrdf_gts::v2::{
    CompactionOutcome, FrameCompression, Line, RdfFold, ReadCapacity, ReadGraph, ReferenceFold,
    Term, compact, read, write_canonical_segment, write_rdf_segment,
};

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

const DEFAULT_ROWS: usize = 100_000;

fn iri(text: String) -> Term<'static> {
    Term::Iri(Cow::Owned(text))
}

/// Rows that repeat a small vocabulary, as log records do.
fn log_fold(rows: usize) -> RdfFold {
    let mut fold = RdfFold::default();
    let predicates: Vec<_> = (0..4)
        .map(|p| {
            fold.intern_term(iri(format!("https://example.org/p/{p}")))
                .unwrap()
        })
        .collect();
    let graphs: Vec<_> = (0..3)
        .map(|g| {
            fold.intern_term(iri(format!("https://example.org/g/{g}")))
                .unwrap()
        })
        .collect();
    let levels: Vec<_> = (0..8)
        .map(|l| {
            fold.intern_term(iri(format!("https://example.org/level/{l}")))
                .unwrap()
        })
        .collect();
    for index in 0..rows {
        let subject = fold
            .intern_term(iri(format!("https://example.org/log/{index}")))
            .unwrap();
        fold.add_line(Line::Quad(
            [subject, predicates[index % 4], levels[index % 8]],
            Some(graphs[index % 3]),
        ))
        .unwrap();
    }
    fold
}

/// Rows with distinct subjects and objects.
fn quad_fold(rows: usize) -> RdfFold {
    let mut fold = RdfFold::default();
    let predicates: Vec<_> = (0..4)
        .map(|p| {
            fold.intern_term(iri(format!("https://example.org/p/{p}")))
                .unwrap()
        })
        .collect();
    let graph = fold
        .intern_term(iri("https://example.org/g/0".to_owned()))
        .unwrap();
    for index in 0..rows {
        let subject = fold
            .intern_term(iri(format!("https://example.org/s/{index}")))
            .unwrap();
        let object = fold
            .intern_term(iri(format!("https://example.org/o/{index}")))
            .unwrap();
        fold.add_line(Line::Quad(
            [subject, predicates[index % 4], object],
            Some(graph),
        ))
        .unwrap();
    }
    fold
}

fn rows() -> usize {
    match std::env::var("PURRDF_BENCH_ROWS") {
        Ok(value) => value
            .parse()
            .unwrap_or_else(|e| panic!("PURRDF_BENCH_ROWS must be a row count: {e}")),
        Err(std::env::VarError::NotPresent) => DEFAULT_ROWS,
        Err(e) => panic!("PURRDF_BENCH_ROWS is not readable: {e}"),
    }
}

fn report(
    fixture: &str,
    path: &str,
    rows: usize,
    micros: u128,
    cost: &purrdf_alloc_probe::Measurement,
    out: usize,
) {
    println!(
        "v2_canonical_direct fixture={fixture} path={path} rows={rows} micros={micros} peak_working_bytes={} allocations={} requested_bytes={} out_bytes={out}",
        cost.peak_working_bytes, cost.allocations, cost.requested_bytes
    );
}

fn run(fixture: &str, fold: &RdfFold, rows: usize) {
    let level = FrameCompression::level(12).expect("level 12 is valid");
    let limit = Limit::new(u64::MAX);

    let window = CurrentThreadWindow::open();
    let started = Instant::now();
    let direct = write_canonical_segment(
        fold,
        &ReferenceFold::default(),
        &[],
        level,
        limit,
        &mut LabellingCapacity::new(u64::MAX, u64::MAX),
        Vec::new(),
    )
    .expect("the fold writes canonically");
    let micros = started.elapsed().as_micros();
    let cost = window.close();
    report(
        fixture,
        "write_canonical",
        rows,
        micros,
        &cost,
        direct.len(),
    );

    let window = CurrentThreadWindow::open();
    let started = Instant::now();
    let segment = write_rdf_segment(fold, Vec::new()).expect("the fold writes a segment");
    let ReadGraph::Second(graph) =
        read(&segment, ReadCapacity::default()).expect("the segment reads")
    else {
        panic!("the plain segment reads as GTS v2");
    };
    let CompactionOutcome::Written(pipeline) = compact(
        &graph,
        None,
        limit,
        &mut LabellingCapacity::new(u64::MAX, u64::MAX),
        Vec::new(),
    )
    .expect("the segment compacts")
    .outcome
    else {
        panic!("the fold compacts");
    };
    let micros = started.elapsed().as_micros();
    let cost = window.close();
    assert_eq!(pipeline, direct, "the direct output equals the old path");
    report(
        fixture,
        "write_read_compact",
        rows,
        micros,
        &cost,
        pipeline.len(),
    );
}

fn main() {
    let rows = rows();
    run("log", &log_fold(rows), rows);
    run("quad", &quad_fold(rows), rows);
}
