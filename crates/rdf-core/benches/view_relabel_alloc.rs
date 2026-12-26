// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Allocation cost of canonical relabelling over a delta view in a separate
//! counting-allocator process: freezing the delta and relabelling the frozen
//! dataset, against relabelling the view in place. Each window opens after the
//! fixture exists and closes with the relabelled output alive; reporting and
//! output destruction are outside it. Report-only.
//!
//! Four rows separate the cost. `delta_freeze_then_relabel` and
//! `delta_view_relabel` are the two paths to the relabelled dataset; their
//! difference is the materialization the view path removes. `frozen_label_only`
//! and `delta_view_label_only` run the labelling alone, with no output, over the
//! frozen copy and over the view: equal figures show the labelling reads the
//! view in place and copies nothing the dataset form does not. What the relabel
//! rows hold beyond the labelling is the one output build and freeze.

use std::hint::black_box;

use purrdf_core::{
    CANON_CORPUS_POLICY, CanonicalizationControl, RdfDataset, canonical_relabel,
    canonical_relabel_view, try_canonical_digest_view,
};
use thin_rust_alloc_probe::{CountingAllocator, WholeProcessWindow};

#[path = "support/view_relabel_fixture.rs"]
mod fixture;

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

fn measure<T>(
    label: &str,
    operation: impl FnOnce() -> T,
    quads: impl FnOnce(&T) -> usize,
) -> usize {
    let window = WholeProcessWindow::open();
    let result = black_box(operation());
    let measured = window.close();
    let quads = quads(&result);
    println!(
        "[view_relabel_alloc] {label}: quads={quads} allocations={} requested_bytes={} \
         retained_bytes={} peak_working_bytes={}",
        measured.allocations,
        measured.requested_bytes,
        measured.retained_bytes,
        measured.peak_working_bytes,
    );
    quads
}

fn main() {
    let base = fixture::base();
    let delta = fixture::delta(&base);
    let view = delta.snapshot_view().expect("delta view publishes");
    let frozen = delta.freeze().expect("delta freezes");
    let expected = frozen.quad_count();
    let dataset_quads = RdfDataset::quad_count;
    let through_copy = measure(
        "delta_freeze_then_relabel",
        || {
            let frozen = delta.freeze().expect("delta freezes");
            canonical_relabel(
                &frozen,
                &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None),
            )
            .expect("dataset relabels")
        },
        dataset_quads,
    );
    let in_place = measure(
        "delta_view_relabel",
        || {
            canonical_relabel_view(
                &view,
                &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None),
            )
            .expect("view relabels")
        },
        dataset_quads,
    );
    assert_eq!(
        through_copy, in_place,
        "both paths relabel the same contents"
    );
    assert_eq!(
        through_copy, expected,
        "the relabelled dataset keeps every quad"
    );
    let digest_of_copy = measure(
        "frozen_label_only",
        || {
            try_canonical_digest_view(
                &*frozen,
                &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None),
            )
            .expect("dataset labels")
        },
        |_| expected,
    );
    let digest_of_view = measure(
        "delta_view_label_only",
        || {
            try_canonical_digest_view(
                &view,
                &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None),
            )
            .expect("view labels")
        },
        |_| expected,
    );
    assert_eq!(digest_of_copy, digest_of_view);
}
