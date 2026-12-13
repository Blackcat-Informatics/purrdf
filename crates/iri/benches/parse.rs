// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

// Bench targets are not public API, so the workspace `missing_docs` lint is
// not asked of their items.
#![allow(missing_docs)]

//! IRI/URI parse+validate hot-path benchmark.
//!
//! Report-only, `cargo bench -p purrdf-iri --bench parse`. `purrdf_iri::parse`
//! validates every component character-by-character; this exercises the ASCII
//! character-class checks (the const class-bitmap LUT) across a representative
//! corpus — an http URL with path/query/fragment, an IPv6 IP-literal authority, a
//! long percent-encoded path, a non-ASCII `ucschar` IRI, and a scheme-heavy set.
//!
//! `iri_resolve/dot_segments` is the RFC-3986 §5 resolve path: relative references
//! dense in `.`/`..` segments against a deep base, so the §5.2.4 remove-dot-segments
//! walk over borrowed segments is the measured cost.

#[path = "support/references.rs"]
mod references;

use purrdf_iri::{BaseIri, BaseOrigin, BaseScope, parse};
use purrdf_testkit::bench::{Bench, Throughput, bench_group, bench_main, black_box};

/// The representative corpus. Each entry is parsed+validated per iteration; the mix
/// keeps every component validator (scheme, authority/host, path, query, fragment) on
/// the hot path so the LUT change is measurable rather than dominated by one shape.
const CORPUS: &[&str] = &[
    "https://user@example.org:8443/path/to/resource?q=1&lang=en#section-2",
    "https://[2001:db8::7334]:443/api/v2/items?filter=active#top",
    "http://example.org/a/very/long/percent%20encoded/path%2Fsegment/with/many/components/deep",
    "https://例え.example.org/パス/ページ?クエリ=値#フラグメント",
    "urn:isbn:0451450523",
    "file:///home/user/documents/report.pdf",
    "mailto:someone@example.org",
    "ftp://ftp.example.org/pub/files/archive.tar.gz",
    "https://example.org/",
    "coap+tcp://node.example.org/.well-known/core",
];

/// Relative references heavy in `.`/`..` segments exercise RFC 3986 §5.2.4.
const RESOLVE_REFS: &[&str] = &[
    "../../a/./b/../c",
    "./x/./y/../../z/./w",
    "../../../../../../../../deep/../../root",
    "g/./h/../i/./j/../k/./l/../m",
    "/a/./b/../c/./d/../e/./f/../g",
    "../.././../a/b/c/d/e/../../../../f",
    ".",
    "..",
    "./",
    "../",
];

fn bench_resolve(c: &mut Bench) {
    let base = parse(references::BASE).expect("resolve base is valid");
    let total_bytes: usize = RESOLVE_REFS.iter().map(|s| s.len()).sum();
    let mut group = c.benchmark_group("iri_resolve");
    group.throughput(Throughput::Bytes(total_bytes as u64));
    group.bench_function("dot_segments", |bencher| {
        bencher.iter(|| {
            for &reference in RESOLVE_REFS {
                let resolved = base
                    .resolve(black_box(reference))
                    .expect("reference resolves against the base");
                black_box(resolved);
            }
        });
    });
    group.finish();

    let scope = BaseScope::rooted(
        BaseIri::parse(references::BASE).unwrap(),
        BaseOrigin::Caller,
    );
    let mut group = c.benchmark_group("iri_resolve_scope");
    for &(name, reference, expected) in references::CASES {
        assert_eq!(scope.resolve(reference).unwrap().as_str(), expected);
        group.throughput(Throughput::Elements(1));
        group.bench_function(name, |bencher| {
            bencher.iter(|| {
                scope
                    .resolve(black_box(reference))
                    .expect("valid reference")
            });
        });
    }
    group.finish();
}

fn bench_parse(c: &mut Bench) {
    let total_bytes: usize = CORPUS.iter().map(|s| s.len()).sum();
    let mut group = c.benchmark_group("iri_parse");
    group.throughput(Throughput::Bytes(total_bytes as u64));
    group.bench_function("corpus", |bencher| {
        bencher.iter(|| {
            for &iri in CORPUS {
                let parsed = parse(black_box(iri)).expect("corpus IRI is valid");
                black_box(parsed);
            }
        });
    });
    group.finish();
}

fn bench_relativize(c: &mut Bench) {
    let base = BaseIri::parse(references::BASE).expect("valid base");
    let target = parse(references::TARGET).expect("valid target");
    assert_eq!(
        base.relativize(&target).as_deref(),
        Some(references::RELATIVE)
    );
    let mut group = c.benchmark_group("iri_relativize");
    group.throughput(Throughput::Elements(1));
    group.bench_function("sibling", |bencher| {
        bencher.iter(|| base.relativize(black_box(&target)).expect("same authority"));
    });
    group.finish();
}

bench_group!(benches, bench_parse, bench_resolve, bench_relativize);
bench_main!(benches);
