// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

// Bench targets are not public API, so the workspace `missing_docs` lint is
// not asked of their items.
#![allow(missing_docs)]

//! Timed benchmark of reading the `purrdf` command line: the largest invocation the tree
//! accepts (a `query` that names about forty options), the smallest, and a refusal.
//!
//! Report-only. Only the argument parser is timed; no command runs.

use std::ffi::OsString;
use std::hint::black_box;

use purrdf_cli::check_command_line;
use purrdf_testkit::bench::{Bench, bench_group, bench_main};

/// A `query` that names options of every kind: switches, values, repeated values, optional
/// values, choices, numbers and global options before and after the subcommand.
fn largest() -> Vec<OsString> {
    [
        "--canonical-search",
        "100000",
        "--canonicalization-receipts",
        "-",
        "--gts-safe-read",
        "--gts-read-limit",
        "rows=100",
        "--gts-read-limit",
        "items=100",
        "--loss-ledger=ledger.txt",
        "--jsonld-options",
        "options.json",
        "query",
        "--data",
        "data.ttl",
        "--base",
        "https://example.org/base/",
        "--entailment",
        "rdfs",
        "--report=report.json",
        "--import",
        "https://example.org/a=a.ttl",
        "--import",
        "https://example.org/b=b.ttl",
        "--max-stored-facts",
        "1000000",
        "--max-join-steps",
        "1000000",
        "--max-term-arena-bytes",
        "67108864",
        "--results-format",
        "json",
        "--fuel",
        "1000000",
        "--deadline",
        "30s",
        "--max-answers",
        "100000",
        "--max-intermediate-cells",
        "10000000",
        "--max-scratch-bytes",
        "67108864",
        "--max-remote-requests",
        "0",
        "--max-udf-depth",
        "8",
        "--xpath-regex",
        "xpath-3.1-2017-03-21",
        "--now",
        "2026-01-01T00:00:00Z",
        "--entropy-seed",
        "7",
        "SELECT ?s ?p ?o WHERE { ?s ?p ?o }",
    ]
    .map(OsString::from)
    .to_vec()
}

fn parse(c: &mut Bench) {
    let large = largest();
    assert!(
        check_command_line(&large).is_ok(),
        "the largest invocation must be a valid command line"
    );
    let small = ["convert", "in.ttl", "out.nt"].map(OsString::from);
    let refused = ["query", "--data", "data.ttl", "--fuel", "many", "ASK {}"].map(OsString::from);
    let mut group = c.benchmark_group("command_line");
    group.bench_function("largest_invocation", |b| {
        b.iter(|| black_box(check_command_line(black_box(&large))));
    });
    group.bench_function("smallest_invocation", |b| {
        b.iter(|| black_box(check_command_line(black_box(&small))));
    });
    group.bench_function("refused_value", |b| {
        b.iter(|| black_box(check_command_line(black_box(&refused))));
    });
    group.finish();
}

bench_group!(benches, parse);
bench_main!(benches);
