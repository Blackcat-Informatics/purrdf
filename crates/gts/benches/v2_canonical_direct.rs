// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Peak working allocations and throughput of the direct canonical writer
//! against the write, read and compact path, on a log-shaped and a quad-heavy fold.
//!
//! Report-only. Peak bytes and allocation counts are exact for a given build;
//! wall-clock times are printed for orientation and are not claims under host
//! load. The allocation probe counts worker threads but does not measure RSS.
//! Per-stage figures exclude existing inputs and record incremental working
//! allocations. The row count comes from `PURRDF_BENCH_ROWS` (default 100,000).
//! To observe process high water, run the built benchmark executable under a
//! host process timer for one `PURRDF_BENCH_FIXTURE` (`log` or `quad`) and one
//! `PURRDF_BENCH_THROUGH` phase (`write`, `read`, or `compact`). That measurement
//! includes fixture construction and the prerequisites of the selected phase.

use std::borrow::Cow;
use std::time::Instant;

use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
use purrdf_gts::v2::{
    CompactionOutcome, FrameCompression, Line, RdfFold, ReadCapacity, ReadGraph, ReferenceFold,
    Term, compact, read, write_canonical_segment, write_rdf_segment,
};
use thin_rust_alloc_probe::{CountingAllocator, Measurement, WholeProcessWindow};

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
    cost: &Measurement,
    wire_bytes: usize,
) {
    let rows_per_second = rows as u128 * 1_000_000 / micros.max(1);
    println!(
        "v2_canonical_direct fixture={fixture} path={path} rows={rows} micros={micros} rows_per_second={rows_per_second} peak_working_bytes={} allocations={} requested_bytes={} wire_bytes={wire_bytes}",
        cost.peak_working_bytes, cost.allocations, cost.requested_bytes
    );
}

fn metered<T>(window: &WholeProcessWindow, stage: impl FnOnce() -> T) -> (T, u128, Measurement) {
    let ((value, micros), cost) = window.metered(|| {
        let started = Instant::now();
        let value = stage();
        (value, started.elapsed().as_micros())
    });
    (value, micros, cost)
}

fn direct(fixture: &str, fold: &RdfFold, rows: usize) -> Vec<u8> {
    let level = FrameCompression::level(12).expect("level 12 is valid");
    let limit = Limit::new(u64::MAX);

    let window = WholeProcessWindow::open();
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

    direct
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Through {
    Canonical,
    Write,
    Read,
    Compact,
    Compare,
}

fn run(fixture: &str, fold: &RdfFold, rows: usize, through: Through) {
    if through == Through::Canonical {
        drop(direct(fixture, fold, rows));
        return;
    }
    let expected = (through == Through::Compare).then(|| direct(fixture, fold, rows));
    let limit = Limit::new(u64::MAX);
    let window = WholeProcessWindow::open();
    let started = Instant::now();
    let (segment, write_micros, write_cost) = metered(&window, || {
        write_rdf_segment(fold, Vec::new()).expect("the fold writes a segment")
    });
    if through == Through::Write {
        drop(window);
        report(
            fixture,
            "write",
            rows,
            write_micros,
            &write_cost,
            segment.len(),
        );
        return;
    }
    let (decoded, read_micros, read_cost) = metered(&window, || {
        read(&segment, ReadCapacity::default()).expect("the segment reads")
    });
    let ReadGraph::Second(graph) = decoded else {
        panic!("the plain segment reads as GTS v2");
    };
    if through == Through::Read {
        drop(window);
        report(
            fixture,
            "read",
            rows,
            read_micros,
            &read_cost,
            segment.len(),
        );
        return;
    }
    let (compacted, compact_micros, compact_cost) = metered(&window, || {
        compact(
            &graph,
            None,
            limit,
            &mut LabellingCapacity::new(u64::MAX, u64::MAX),
            Vec::new(),
        )
        .expect("the segment compacts")
    });
    let CompactionOutcome::Written(pipeline) = compacted.outcome else {
        panic!("the fold compacts");
    };
    let micros = started.elapsed().as_micros();
    let cost = window.close();
    if let Some(expected) = expected {
        assert_eq!(
            pipeline, expected,
            "the direct output equals the composed path"
        );
    } else {
        report(
            fixture,
            "compact",
            rows,
            compact_micros,
            &compact_cost,
            pipeline.len(),
        );
        return;
    }
    for (stage, micros, cost, bytes) in [
        ("write", write_micros, write_cost, segment.len()),
        ("read", read_micros, read_cost, segment.len()),
        ("compact", compact_micros, compact_cost, pipeline.len()),
    ] {
        report(fixture, stage, rows, micros, &cost, bytes);
    }
    report(
        fixture,
        "write_read_compact",
        rows,
        micros,
        &cost,
        pipeline.len(),
    );
}

fn setting(name: &str, default: &str) -> String {
    match std::env::var(name) {
        Ok(value) => value,
        Err(std::env::VarError::NotPresent) => default.to_owned(),
        Err(error) => panic!("{name} is not readable: {error}"),
    }
}

fn main() {
    let rows = rows();
    let through = match setting("PURRDF_BENCH_THROUGH", "compare").as_str() {
        "canonical" => Through::Canonical,
        "write" => Through::Write,
        "read" => Through::Read,
        "compact" => Through::Compact,
        "compare" => Through::Compare,
        _ => panic!("PURRDF_BENCH_THROUGH must be canonical, write, read, compact, or compare"),
    };
    match setting("PURRDF_BENCH_FIXTURE", "both").as_str() {
        "log" => run("log", &log_fold(rows), rows, through),
        "quad" => run("quad", &quad_fold(rows), rows, through),
        "both" => {
            run("log", &log_fold(rows), rows, through);
            run("quad", &quad_fold(rows), rows, through);
        }
        _ => panic!("PURRDF_BENCH_FIXTURE must be log, quad, or both"),
    }
}
