// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Writer payload reuse on a log-shaped fixture: stored bytes, compression
//! work, retained index and filter bytes and allocation of the live writer
//! plain, compressed, deduplicated and compressed-deduplicated, and the
//! summary filter's avoided probes and measured false-positive rate.

use purrdf_gts::v2::{
    FrameCompression, PayloadReuse, ReadCapacity, ReadGraph, ReuseCounters, ReuseRetained,
    SegmentWriter, read,
};
use purrdf_testkit::bench::{Bench, BenchmarkId, bench_group, bench_main, black_box};
use thin_rust_alloc_probe::{CountingAllocator, CurrentThreadWindow};

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

/// Records in the fixture.
const RECORDS: usize = 20_000;
/// The compression threshold: shorter payloads are neither compressed nor
/// referenced.
const THRESHOLD: usize = 64;
/// The zstd level of the compressed configurations.
const LEVEL: i32 = 3;
/// Entry limit and combined reservation for payload copies and filter blocks.
const ENTRIES: usize = 1 << 16;
const BYTES: u64 = 1 << 26;
const FILTER_BUDGET: u64 = 1 << 16;

/// Log-shaped records, one blob each: three in four are status lines drawn
/// from 231 distinct texts and repeat throughout the log; every fourth is a
/// unique request line.
fn log_fixture() -> Vec<Vec<u8>> {
    (0..RECORDS)
        .map(|index| {
            if index % 4 == 0 {
                format!(
                    "2026-01-01T{:02}:{:02}:{:02}Z WARN service=ingest request={index} retry={} upstream=10.0.{}.{}\n",
                    index / 3600 % 24,
                    index / 60 % 60,
                    index % 60,
                    index % 5,
                    index % 251,
                    index % 241,
                )
                .into_bytes()
            } else {
                format!(
                    "INFO service=ingest shard={} status=ok route=/v1/items/{} cache=hit\n",
                    index % 7,
                    index % 11
                )
                .repeat(1 + index % 3)
                .into_bytes()
            }
        })
        .collect()
}

#[derive(Clone, Copy)]
struct Config {
    label: &'static str,
    compressed: bool,
    reuse: Option<PayloadReuse>,
}

struct Written {
    bytes: Vec<u8>,
    counters: Option<ReuseCounters>,
    retained: Option<ReuseRetained>,
}

fn write(config: Config, records: &[Vec<u8>]) -> Written {
    let mut writer = match config.reuse {
        Some(reuse) => SegmentWriter::new_live_reusing(Vec::new(), reuse).unwrap(),
        None => SegmentWriter::new_live(Vec::new()).unwrap(),
    };
    if config.compressed {
        writer = writer.compressed(FrameCompression::level(LEVEL).unwrap());
    }
    for record in records {
        writer.add_blob(record, Some("text/plain")).unwrap();
    }
    writer.add_commit().unwrap();
    Written {
        counters: writer.reuse_counters(),
        retained: writer.reuse_retained(),
        bytes: writer.into_inner(),
    }
}

/// Bytes handed to the compressor: every payload at the threshold or
/// above that the writer did not write as a reference.
fn compressed_input(config: Config, records: &[Vec<u8>], counters: Option<ReuseCounters>) -> u64 {
    if !config.compressed {
        return 0;
    }
    let eligible: u64 = records
        .iter()
        .filter(|record| record.len() >= THRESHOLD)
        .map(|record| record.len() as u64)
        .sum();
    eligible - counters.map_or(0, |counters| counters.reused_bytes)
}

/// Positive filter answers for absent payloads over the queries for absent
/// payloads.
#[allow(
    clippy::cast_precision_loss,
    reason = "a reported rate over counts far below 2^52"
)]
fn false_positive_rate(counters: ReuseCounters) -> f64 {
    let absent = counters.offered - counters.reused - counters.collisions;
    if absent == 0 {
        return 0.0;
    }
    counters.filter_false_positives as f64 / absent as f64
}

fn reuse_writer(bench: &mut Bench) {
    let records = log_fixture();
    let payload: u64 = records.iter().map(|record| record.len() as u64).sum();
    println!(
        "fixture=log records={RECORDS} payload_bytes={payload} filter_target={}",
        PayloadReuse::FILTER_FALSE_POSITIVE_TARGET
    );
    let index = PayloadReuse::new(ENTRIES, BYTES);
    let reserved = index.with_filter_reservation(FILTER_BUDGET);
    let filtered = index.with_filter(FILTER_BUDGET);
    let filter_bytes = filtered.filter_layout().unwrap().bytes;
    println!(
        "entry_limit={ENTRIES} copy_limit_without_reservation={BYTES} copy_limit_with_reservation={} filter_reservation_bytes={filter_bytes}",
        BYTES - filter_bytes
    );
    let mut reserved_lookups = 0;
    let mut group = bench.benchmark_group("gts_v2_payload_reuse");
    for config in [
        Config {
            label: "plain",
            compressed: false,
            reuse: None,
        },
        Config {
            label: "compressed",
            compressed: true,
            reuse: None,
        },
        Config {
            label: "deduplicated",
            compressed: false,
            reuse: Some(index),
        },
        Config {
            label: "compressed_deduplicated",
            compressed: true,
            reuse: Some(reserved),
        },
        Config {
            label: "compressed_deduplicated_filter",
            compressed: true,
            reuse: Some(filtered),
        },
    ] {
        let window = CurrentThreadWindow::open();
        let written = write(config, &records);
        let write_cost = window.close();
        let window = CurrentThreadWindow::open();
        let ReadGraph::Second(graph) = read(&written.bytes, ReadCapacity::default()).unwrap()
        else {
            panic!("a v2 segment");
        };
        assert!(graph.frame_failures.is_empty());
        drop(graph);
        let read_cost = window.close();
        let counters = written.counters.unwrap_or_default();
        let retained = written.retained.unwrap_or_default();
        let layout = config.reuse.and_then(PayloadReuse::filter_layout);
        if config.reuse == Some(reserved) {
            reserved_lookups = counters.lookups;
        }
        let avoided_lookups = layout.map_or(0, |_| reserved_lookups - counters.lookups);
        println!(
            "variant={} stored_bytes={} compressor_input_bytes={} offered={} lookups={} avoided_lookups={avoided_lookups} reused={} reused_bytes={} collisions={} not_indexed={} filter_false_positives={} measured_false_positive_rate={:.4} expected_false_positive_rate={:.4} filter_hashes={} retained_index_bytes={} retained_filter_bytes={} write_{write_cost} read_{read_cost}",
            config.label,
            written.bytes.len(),
            compressed_input(config, &records, written.counters),
            counters.offered,
            counters.lookups,
            counters.reused,
            counters.reused_bytes,
            counters.collisions,
            counters.not_indexed,
            counters.filter_false_positives,
            false_positive_rate(counters),
            layout.map_or(0.0, |layout| layout.expected_false_positive_rate),
            layout.map_or(0, |layout| layout.hashes),
            retained.index_bytes,
            retained.filter_bytes,
        );
        group.bench_function(BenchmarkId::new("write", config.label), |b| {
            b.iter(|| black_box(write(config, &records)));
        });
    }
    group.finish();
}

bench_group!(benches, reuse_writer);
bench_main!(benches);
