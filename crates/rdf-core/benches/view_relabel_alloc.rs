// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Allocation cost of canonical relabelling over a delta view in a separate
//! counting-allocator process: freezing the delta and relabelling the frozen
//! dataset, against relabelling the view in place. Each window opens after the
//! fixture exists and closes with the relabelled output alive; reporting and
//! output destruction are outside it. Report-only.

use std::hint::black_box;

use purrdf_alloc_probe::{CountingAllocator, WholeProcessWindow};
use purrdf_core::{
    CANON_CORPUS_POLICY, CanonicalizationControl, RdfDataset, canonical_relabel,
    canonical_relabel_view,
};

#[path = "support/view_relabel_fixture.rs"]
mod fixture;

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

fn measure(label: &str, operation: impl FnOnce() -> RdfDataset) -> usize {
    let window = WholeProcessWindow::open();
    let relabelled = black_box(operation());
    let measured = window.close();
    println!(
        "[view_relabel_alloc] {label}: quads={} allocations={} requested_bytes={} \
         retained_bytes={} peak_working_bytes={}",
        relabelled.quad_count(),
        measured.allocations,
        measured.requested_bytes,
        measured.retained_bytes,
        measured.peak_working_bytes,
    );
    relabelled.quad_count()
}

fn main() {
    let base = fixture::base();
    let delta = fixture::delta(&base);
    let view = delta.snapshot_view().expect("delta view publishes");
    let through_copy = measure("delta_freeze_then_relabel", || {
        let frozen = delta.freeze().expect("delta freezes");
        canonical_relabel(
            &frozen,
            &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None),
        )
        .expect("dataset relabels")
    });
    let in_place = measure("delta_view_relabel", || {
        canonical_relabel_view(
            &view,
            &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None),
        )
        .expect("view relabels")
    });
    assert_eq!(
        through_copy, in_place,
        "both paths relabel the same contents"
    );
}
