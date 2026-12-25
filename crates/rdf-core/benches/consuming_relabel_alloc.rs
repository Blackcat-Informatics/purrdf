// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Peak live bytes of canonical relabelling that borrows its input against the
//! variant that consumes it, in a separate counting-allocator process.
//!
//! The input is built before each window opens. Each window opens with a
//! ballast as large as the input, so live bytes never drop below the level at
//! open when the consuming run frees input rows; the window span is then the
//! absolute peak of live bytes, the input included. Report-only.

use std::hint::black_box;
use std::sync::Arc;

use purrdf_core::{
    BlankScope, CANON_CORPUS_POLICY, CanonicalizationControl, RdfDataset, RdfDatasetBuilder,
    ir::canon::{canonical_relabel, canonical_relabel_consuming},
};
use thin_rust_alloc_probe::{CountingAllocator, WholeProcessWindow};

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

/// Ground statements over a small term pool, so the statement rows rather than
/// the dictionary dominate, plus an anchored blank-node chain to label.
const GROUND_ROWS: usize = 2_000_000;
const SUBJECTS: usize = 2_000;
const CHAIN_BLANKS: usize = 512;

fn build() -> RdfDataset {
    let mut b = RdfDatasetBuilder::new();
    let subjects: Vec<_> = (0..SUBJECTS)
        .map(|n| b.intern_iri(&format!("http://example.org/s{n}")).unwrap())
        .collect();
    let predicates: Vec<_> = (0..50)
        .map(|n| b.intern_iri(&format!("http://example.org/p{n}")).unwrap())
        .collect();
    for row in 0..GROUND_ROWS {
        let s = subjects[row % SUBJECTS];
        let o = subjects[(row / SUBJECTS) % SUBJECTS];
        let p = predicates[row / (SUBJECTS * SUBJECTS) % predicates.len()];
        b.push_quad(s, p, o, None).unwrap();
    }
    let anchor = b.intern_iri("http://example.org/anchor").unwrap();
    let link = b.intern_iri("http://example.org/link").unwrap();
    let mut previous = b.intern_blank("c0", BlankScope::DEFAULT).unwrap();
    b.push_quad(anchor, link, previous, None).unwrap();
    for index in 1..CHAIN_BLANKS {
        let next = b
            .intern_blank(&format!("c{index}"), BlankScope::DEFAULT)
            .unwrap();
        b.push_quad(previous, link, next, None).unwrap();
        previous = next;
    }
    Arc::try_unwrap(b.freeze().unwrap()).expect("a fresh freeze has one owner")
}

/// Run `operation` in a window that opens with a ballast of `input_bytes` live
/// bytes, so that live bytes never fall below the level at open however much of
/// the input the operation frees. The window's span is then the ballast plus
/// the highest live level the operation reached above its starting point, and
/// the absolute peak is the input's own bytes plus that level.
fn peak_of<T>(input_bytes: i64, operation: impl FnOnce() -> T) -> (T, i64, String) {
    let window = WholeProcessWindow::open();
    let ballast: Vec<u8> = Vec::with_capacity(usize::try_from(input_bytes).unwrap());
    let ballast = black_box(ballast);
    let result = black_box(operation());
    let measured = window.close();
    drop(ballast);
    let above_start = measured.peak_working_bytes;
    (result, above_start, measured.to_string())
}

fn main() {
    let window = WholeProcessWindow::open();
    let probe = black_box(build());
    let input_bytes = window.close().retained_bytes;
    drop(probe);

    let input = build();
    let (borrowed, span, line) = peak_of(input_bytes, || {
        canonical_relabel(
            &input,
            &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None),
        )
        .expect("relabels")
    });
    println!(
        "[consuming_relabel_alloc] borrowed: quads={} input_live_bytes={input_bytes} {line} \
         absolute_peak_bytes={}",
        borrowed.quad_count(),
        span,
    );
    drop(borrowed);
    drop(input);

    let input = build();
    let (consumed, span, line) = peak_of(input_bytes, move || {
        canonical_relabel_consuming(
            input,
            &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None),
        )
        .expect("relabels")
    });
    println!(
        "[consuming_relabel_alloc] consuming: quads={} input_live_bytes={input_bytes} {line} \
         absolute_peak_bytes={}",
        consumed.quad_count(),
        span,
    );
}
