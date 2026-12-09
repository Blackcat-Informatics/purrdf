// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Report-only timing of canonical relabelling over a delta view: the concrete
//! entry after freezing the delta into a dataset, against the generic entry
//! reading the view in place. Both produce the same relabelled dataset; the
//! generic path does not build the intermediate frozen copy. No threshold is
//! asserted. See `view_relabel_alloc` for the allocation counts.

#[path = "support/view_relabel_fixture.rs"]
mod fixture;

use purrdf_core::{
    CANON_CORPUS_POLICY, CanonicalizationControl, canonical_relabel, canonical_relabel_view,
    try_canonical_digest_view,
};
use purrdf_testkit::bench::{Bench, bench_group, bench_main, black_box};

fn bench_relabel(c: &mut Bench) {
    let base = fixture::base();
    let delta = fixture::delta(&base);
    let view = delta.snapshot_view().expect("delta view publishes");
    let frozen = delta.freeze().expect("delta freezes");
    assert_eq!(
        canonical_relabel_view(
            &view,
            &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None)
        )
        .expect("view relabels")
        .quad_count(),
        canonical_relabel(
            &frozen,
            &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None)
        )
        .expect("dataset relabels")
        .quad_count(),
    );
    let mut group = c.benchmark_group("view_relabel");
    group.bench_function("delta_freeze_then_relabel", |bencher| {
        bencher.iter(|| {
            let frozen = black_box(&delta).freeze().unwrap();
            black_box(
                canonical_relabel(
                    &frozen,
                    &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None),
                )
                .unwrap(),
            )
        });
    });
    group.bench_function("delta_view_relabel", |bencher| {
        bencher.iter(|| {
            black_box(
                canonical_relabel_view(
                    black_box(&view),
                    &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None),
                )
                .unwrap(),
            )
        });
    });
    group.bench_function("delta_view_label_only", |bencher| {
        bencher.iter(|| {
            black_box(
                try_canonical_digest_view(
                    black_box(&view),
                    &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None),
                )
                .unwrap(),
            )
        });
    });
    group.finish();
}

bench_group!(benches, bench_relabel);
bench_main!(benches);
