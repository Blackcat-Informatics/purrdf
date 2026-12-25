// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

// Bench entry points and probe helpers are private measurement tooling, not API.
#![allow(missing_docs)]

//! Report-only allocation demand of snapshot emission through `SnapshotBuilder`.
//!
//! `cargo bench -p purrdf-rdf --bench gts_emit_alloc`. The fixture is parsed
//! before any window opens. Each case opens one whole-process window, ingests the
//! datasets into a builder (the sample taken there is what the builder holds),
//! then meters the emission call as a leg, so the window's peak covers the
//! builder, the payload and the compressed output together. Emission's peak above
//! what the builder held is the window peak less that sample. Counts and bytes
//! only; no time is measured.
//!
//! Instruction counts per call come from the host's `perf stat -e
//! instructions:u` over this binary, never from a clock here. Set
//! `PURRDF_GTS_EMIT_CALLS=<n>` to run `n` calls and nothing else, with
//! `PURRDF_GTS_EMIT_MODE=ingest` (builder construction alone), `emit`
//! (construction and the consuming emission) or `emit_borrowed` (construction and the borrowing emission) and `PURRDF_GTS_EMIT_QUADS=<n>`; the per-call
//! figure is the difference between an `n`-call run and a zero-call run, over `n`.
//!
//! Set `PURRDF_GTS_ID_QUADS=<n>` to measure the allocations and peak working
//! bytes of the snapshot content ID alone, after building the same fixture.

use purrdf_gts::wire::{canonical, iter_items};
use purrdf_lex::cbor::{Value, encoded_len};
use thin_rust_alloc_probe::{CountingAllocator, WholeProcessWindow};

#[path = "../tests/support/gts_emit.rs"]
mod fixture;

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

const ROUTINE_QUADS: [usize; 2] = [4_096, 16_384];

/// The default zstd chain, a pass-through chain (no compressor working memory)
/// and the empty chain (the payload embedded unencoded).
fn chains() -> [(&'static str, Option<Vec<String>>); 3] {
    [
        ("zstd", None),
        ("identity", Some(vec!["identity".to_owned()])),
        ("empty", Some(Vec::new())),
    ]
}

fn env_usize(name: &str) -> Option<usize> {
    std::env::var(name).ok().map(|value| {
        value
            .parse()
            .unwrap_or_else(|_| panic!("{name} must be a decimal count, got {value:?}"))
    })
}

fn calls(n: usize, quads: usize, form: Option<fixture::Form>) {
    let datasets = fixture::datasets(quads);
    for _ in 0..n {
        let builder = fixture::builder(&datasets);
        match form {
            Some(form) => {
                std::hint::black_box(fixture::emit(builder, form, None, false, false));
            }
            None => {
                std::hint::black_box(builder);
            }
        }
    }
}

fn main() {
    if let Some(quads) = env_usize("PURRDF_GTS_ID_QUADS") {
        let datasets = fixture::datasets(quads);
        let builder = fixture::builder(&datasets);
        let window = WholeProcessWindow::open();
        let (id, leg) = window.metered(|| builder.snapshot_content_id());
        let whole = window.close();
        println!(
            "[gts_snapshot_id_alloc] quads={quads} id={id} allocations={} requested_bytes={} peak_working_bytes={}",
            leg.allocations, leg.requested_bytes, whole.peak_working_bytes,
        );
        return;
    }
    if let Some(n) = env_usize("PURRDF_GTS_EMIT_CALLS") {
        let quads = env_usize("PURRDF_GTS_EMIT_QUADS").unwrap_or(ROUTINE_QUADS[0]);
        let mode = match std::env::var("PURRDF_GTS_EMIT_MODE").as_deref() {
            Ok("emit") => Some(fixture::Form::Owned),
            Ok("emit_borrowed") => Some(fixture::Form::Borrowed),
            Ok("ingest") => None,
            other => {
                panic!("PURRDF_GTS_EMIT_MODE must be ingest, emit or emit_borrowed, got {other:?}")
            }
        };
        calls(n, quads, mode);
        return;
    }
    for quads in ROUTINE_QUADS {
        let datasets = fixture::datasets(quads);
        let payload_bytes = canonical(&fixture::builder(&datasets).snapshot_payload()).len();
        for (name, chain) in chains() {
            for (form_name, form) in [
                ("borrowed", fixture::Form::Borrowed),
                ("owned", fixture::Form::Owned),
            ] {
                let window = WholeProcessWindow::open();
                let builder = fixture::builder(&datasets);
                let held = window.sample();
                let (out, leg) =
                    window.metered(|| fixture::emit(builder, form, chain.clone(), false, false));
                let whole = window.close();
                let out_bytes = out.len();
                // Outside the allocation window. The envelope and header do not
                // count as transform output, and an empty chain embeds a map.
                let (items, torn) = iter_items(&out);
                assert!(torn.is_none());
                let data = items
                    .last()
                    .and_then(|(_, item)| item.get("d"))
                    .expect("the snapshot frame carries data");
                let data_bytes = data
                    .as_bytes()
                    .map_or_else(|| encoded_len(data), <[u8]>::len);
                assert_eq!(matches!(data, Value::Map(_)), name == "empty");
                let payload_plus_output_bytes = payload_bytes + data_bytes;
                drop(out);
                let above = whole.peak_working_bytes - held.retained_bytes;
                println!(
                    "[gts_emit_alloc] form={form_name} chain={name} quads={quads} payload_bytes={payload_bytes} out_bytes={out_bytes} data_bytes={data_bytes} payload_plus_output_bytes={payload_plus_output_bytes} builder_held_bytes={} ingest_allocations={} emit_allocations={} emit_requested_bytes={} emit_retained_bytes={} window_peak_bytes={} emit_peak_above_builder={above} emit_allocations_per_quad={:.3}",
                    held.retained_bytes,
                    held.allocations,
                    leg.allocations,
                    leg.requested_bytes,
                    leg.retained_bytes,
                    whole.peak_working_bytes,
                    leg.allocations as f64 / quads as f64,
                );
            }
        }
    }
}
