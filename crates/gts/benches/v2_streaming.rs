// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Generation 2 streaming throughput and scratch allocation at different source read sizes.

use std::borrow::Cow;
use std::io::{self, Read};
use std::num::NonZeroUsize;

use purrdf_gts::v2::{
    FileEnd, FrameCompression, Item, Line, LinkState, LiveLine, LiveTerm, PackMember, RdfFold,
    ReadCapacity, ReadFailure, SegmentWriter, Term, TermTableBound, ValueName,
    forward::{Event, PointChange, ResultCursor, Stream, Tail},
};
use purrdf_testkit::bench::sink::CountingSink;
use purrdf_testkit::bench::{Bench, BenchmarkId, Throughput, bench_group, bench_main, black_box};
use thin_rust_alloc_probe::{CountingAllocator, CurrentThreadWindow};

#[path = "../tests/support/forward_recovery.rs"]
mod forward_recovery_inputs;
#[path = "../tests/support/log_records.rs"]
mod log_records;
use log_records::log_records;

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

struct Fragmented<'a> {
    bytes: &'a [u8],
    width: usize,
}

impl Read for Fragmented<'_> {
    fn read(&mut self, destination: &mut [u8]) -> io::Result<usize> {
        let count = destination.len().min(self.width);
        self.bytes.read(&mut destination[..count])
    }
}

fn write_blob(bytes: &[u8], width: usize) -> ValueName {
    let mut writer = SegmentWriter::new(io::sink()).unwrap();
    let name = writer
        .add_chunked_blob_from_reader(
            Fragmented { bytes, width },
            bytes.len() as u64,
            NonZeroUsize::new(8).unwrap(),
            None,
        )
        .unwrap();
    black_box(writer.add_commit().unwrap());
    name
}

fn streaming_blob(bench: &mut Bench) {
    let bytes = include_bytes!("../tests/fixtures/v2/P4/chunker-cut-loose.bin");
    let expected = ValueName::of(bytes);
    let mut group = bench.benchmark_group("gts_v2_stream_blob");
    group.throughput(Throughput::Bytes(bytes.len() as u64));
    for width in [1, 8192, 262_144] {
        let window = CurrentThreadWindow::open();
        let name = write_blob(bytes, width);
        let cost = window.close();
        assert_eq!(name, expected);
        println!(
            "read_size={width} allocations={} requested_bytes={} peak_working_bytes={}",
            cost.allocations, cost.requested_bytes, cost.peak_working_bytes
        );
        group.bench_with_input(BenchmarkId::from_parameter(width), &width, |b, &w| {
            b.iter(|| black_box(write_blob(black_box(bytes), w)));
        });
    }
    group.finish();
}

fn read_stream(bytes: &[u8], width: usize) -> (usize, usize, usize) {
    let mut stream = Stream::new(ReadCapacity::default());
    let mut frames = 0;
    let mut arrivals = 0;
    let mut healed = 0;
    for part in bytes.chunks(width) {
        stream
            .feed(part, |event| match event {
                Event::Fold(frame) => {
                    healed += usize::from(frame.checks.link == LinkState::Healed);
                    frames += 1;
                }
                Event::Arrival(_, value) => {
                    black_box(value);
                    arrivals += 1;
                }
                _ => {}
            })
            .unwrap();
    }
    black_box(
        stream
            .result_delta(true, &mut ResultCursor::default(), |_| {})
            .unwrap(),
    );
    (frames, arrivals, healed)
}

// A malformed signatures field holds its frame until the following item
// settles recovery. Both identities include a substantial media type.
fn held_witness() -> Vec<u8> {
    let media = "x".repeat(4096);
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(b"first", Some(&media)).unwrap();
    writer.add_blob(b"next", Some(&media)).unwrap();
    let mut bytes = writer.into_inner();
    let start = Item::first(&bytes).unwrap().unwrap().bytes().len();
    let length = Item::first(&bytes[start..]).unwrap().unwrap().bytes().len();
    bytes[start + length - 1] = 0;
    bytes
}

fn forward_reader(bench: &mut Bench) {
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    for value in 0u8..64 {
        writer.add_blob(&[value; 128], None).unwrap();
    }
    writer.add_commit().unwrap();
    let ordinary = writer.into_inner();
    let held = held_witness();
    let mut group = bench.benchmark_group("gts_v2_forward_reader");
    for (name, bytes, expected) in [
        ("ordinary", ordinary.as_slice(), (65, 128, 0)),
        ("held_witness", held.as_slice(), (2, 2, 0)),
        (
            "pack_recipe_first",
            include_bytes!(
                "../tests/fixtures/v2/P4/rebuild-unit-after-recipe.pack-recipe-first.bin"
            )
            .as_slice(),
            (1, 3, 0),
        ),
        (
            "healed",
            include_bytes!("../tests/fixtures/v2/P1/link-healed-effective.bin").as_slice(),
            (2, 0, 1),
        ),
    ] {
        group.throughput(Throughput::Bytes(bytes.len() as u64));
        for width in [1, 8192] {
            let window = CurrentThreadWindow::open();
            let result = read_stream(bytes, width);
            let cost = window.close();
            assert_eq!(result, expected, "{name}");
            let (observed, arrivals, healed) = result;
            println!(
                "case={name} input_width={width} frames={observed} arrivals={arrivals} healed={healed} {cost}"
            );
            group.bench_with_input(BenchmarkId::new(name, width), &width, |b, &w| {
                b.iter(|| black_box(read_stream(black_box(bytes), w)));
            });
        }
    }
    group.finish();
}

fn read_recovery(input: &[u8]) -> Result<(usize, FileEnd, Option<Tail>), ReadFailure> {
    let mut stream = Stream::new(ReadCapacity::default());
    let mut events = 0;
    for chunk in input.chunks(4096) {
        stream.feed(chunk, |_| events += 1)?;
    }
    let changes = stream.result_delta(true, &mut ResultCursor::default(), |_| {})?;
    let mut end = None;
    let mut tail = None;
    for change in changes.iter() {
        match change {
            PointChange::FileEnd(value) => end = Some(value),
            PointChange::Tail(value) => tail = value,
            _ => {}
        }
    }
    Ok((events, end.expect("the end point reports file end"), tail))
}

fn forward_recovery(bench: &mut Bench) {
    use std::time::Duration;

    use forward_recovery_inputs::{noise, repeated_items, segment};

    let length = 192 * 1024;
    let mut inputs = repeated_items(&segment(), length);
    inputs.push(("random bytes".into(), noise(length)));
    let mut group = bench.benchmark_group("gts_v2_forward_recovery");
    // One read of a complete-item family can already take several seconds.
    group
        .sample_size(10)
        .warm_up_time(Duration::from_millis(500))
        .measurement_time(Duration::from_secs(1));
    for (name, bytes) in inputs {
        group.throughput(Throughput::Bytes(bytes.len() as u64));
        let window = CurrentThreadWindow::open();
        let observed = read_recovery(&bytes);
        let cost = window.close();
        println!(
            "case={name} bytes={} outcome={observed:?} {cost}",
            bytes.len()
        );
        group.bench_with_input(BenchmarkId::from_parameter(name), &bytes, |b, input| {
            b.iter(|| black_box(read_recovery(black_box(input))));
        });
    }
    group.finish();
}

fn recipient_table(bench: &mut Bench) {
    use purrdf_gts::v2::{
        Audience, RecipientWriter, WrapRecipient,
        sealing::{InnerFrame, InnerKind, RecipientSecretKey, SegmentKey},
    };
    // An external declaration for a zero-length object, with the media type absent.
    let mut external = [0; 40];
    external[..5].copy_from_slice(&[0x83, 0x82, 1, 0x58, 32]);
    external[38..].copy_from_slice(&[0x81, 1]);
    let mut group = bench.benchmark_group("gts_v2_recipient_table");
    let key = SegmentKey::from_bytes([7; 32]);
    for count in [4u8, 64] {
        let holders: Vec<_> = (0..count)
            .map(|i| RecipientSecretKey::from_seed(&[i; 32]).public_key().clone())
            .collect();
        let seeds: Vec<_> = (0..count).map(|i| [i; 64]).collect();
        let recipients: Vec<_> = holders
            .iter()
            .zip(&seeds)
            .map(|(public, randomness)| WrapRecipient { public, randomness })
            .collect();
        let write = || {
            let mut writer = RecipientWriter::new(io::sink()).unwrap();
            let id = [0x11; 32];
            writer
                .add_audience(Audience {
                    id,
                    context: b"bench",
                    key: &key,
                    recipients: &recipients,
                })
                .unwrap();
            writer
                .add_sealed(
                    &id,
                    InnerFrame {
                        kind: InnerKind::External,
                        content: &external,
                        payload: &[],
                    },
                    || Ok(0),
                )
                .unwrap()
        };
        let window = CurrentThreadWindow::open();
        let digest = write();
        let cost = window.close();
        println!(
            "recipients={count} first_seal={} {cost}",
            purrdf_hash::hex::encode(&digest)
        );
        group.throughput(Throughput::Elements(u64::from(count)));
        group.bench_function(BenchmarkId::new("first_use", count), |b| {
            b.iter(|| black_box(write()));
        });
    }
    group.finish();
}

fn forward_sealed_rows(bench: &mut Bench) {
    use purrdf_gts::v2::{
        Audience, FrameType, Line, RdfFold, RecipientWriter, SignatureInputs, Term,
        forward::{ArrivalKind, ArrivalStatus, FrameFold, PointChange},
        sealing::{InnerFrame, InnerKind, SealingInputs, SegmentInput, SegmentKey},
    };
    let id = [4; 32];
    let raw = [7; 32];
    let key = SegmentKey::from_bytes(raw);
    let inputs = SealingInputs::new(&[SegmentInput { id, key: &raw }], &[]).unwrap();
    let mut group = bench.benchmark_group("gts_v2_forward_sealed_rows");
    let mut fold = RdfFold::default();
    let graph = fold
        .intern_term(Term::Iri("https://example.org/rows".into()))
        .unwrap();
    fold.add_line(Line::EmptyGraph(graph)).unwrap();
    for count in [64, 2048] {
        let mut writer = RecipientWriter::new(Vec::new()).unwrap();
        writer
            .add_audience(Audience {
                id,
                context: b"rows",
                key: &key,
                recipients: &[],
            })
            .unwrap();
        writer.add_public_rdf(&fold).unwrap();
        for ordinal in 0..count {
            writer
                .add_sealed(
                    &id,
                    InnerFrame {
                        kind: InnerKind::EmptyGraphs,
                        content: &[0x81, 1],
                        payload: &[0x81, 0x81, 0],
                    },
                    || Ok(ordinal),
                )
                .unwrap();
        }
        let wire = writer.into_inner();
        let read = || {
            let mut stream = Stream::with_inputs(
                ReadCapacity::default(),
                SignatureInputs::default(),
                Some(&inputs),
            );
            let mut folded = 0;
            let mut row_arrivals = Vec::new();
            let mut sealed_positions = Vec::new();
            stream
                .feed(&wire, |e| match e {
                    Event::Fold(f) => folded += u64::from(f.state == FrameFold::Folded),
                    Event::Arrival(arrival, _) if arrival.kind == ArrivalKind::Row => {
                        row_arrivals.push((arrival.position, arrival.status));
                    }
                    Event::Frame {
                        position,
                        frame_type: Some(frame_type),
                        ..
                    } if frame_type == FrameType::Sealed as u64 => {
                        sealed_positions.push(position);
                    }
                    _ => {}
                })
                .unwrap();
            let point = stream
                .result_delta(true, &mut ResultCursor::default(), |_| {})
                .unwrap();
            assert!(point.iter().any(|p| p == PointChange::LeftOut(0)));
            assert_eq!(folded, count + 3);
            assert_eq!(
                row_arrivals
                    .iter()
                    .filter(|(position, _)| sealed_positions.contains(position))
                    .filter(|(_, status)| *status == ArrivalStatus::Folded)
                    .count() as u64,
                count
            );
            stream
        };
        let window = CurrentThreadWindow::open();
        let stream = read();
        let cost = window.close();
        drop(stream);
        println!("sealed_rows={count} {cost}");
        group.throughput(Throughput::Elements(count));
        group.bench_function(BenchmarkId::new("held", count), |b| {
            b.iter(|| black_box(read()));
        });
    }
    group.finish();
}

fn write_live(records: &[Vec<u8>], level: Option<i32>) -> Vec<u8> {
    let mut writer = SegmentWriter::new_live(Vec::new()).unwrap();
    if let Some(level) = level {
        writer = writer.compressed(FrameCompression::level(level).unwrap());
    }
    for record in records {
        writer.add_blob(record, None).unwrap();
    }
    writer.add_commit().unwrap();
    writer.into_inner()
}

/// The per-frame cost of the one-shot compressor, which builds a fresh
/// match-finder for every payload: what a writer without reuse pays.
fn one_shot_frames(records: &[Vec<u8>], level: i32) -> usize {
    use purrdf_zstd::encoding::{
        CompressionLevel, CompressionParameters, compress_with_parameters,
    };
    let parameters = CompressionParameters::builder(CompressionLevel::Level(level))
        .window_log(26)
        .build()
        .unwrap();
    records
        .iter()
        .map(|record| compress_with_parameters(record, &parameters).len())
        .sum()
}

// Timing is report-only and is affected by host load. Stored size and
// allocation counts are deterministic.
fn live_compression(bench: &mut Bench) {
    let records = log_records(4000);
    let payload: u64 = records.iter().map(|record| record.len() as u64).sum();
    let mut group = bench.benchmark_group("gts_v2_live_compression");
    group.throughput(Throughput::Bytes(payload));
    for level in [None, Some(1), Some(3), Some(6), Some(12), Some(19)] {
        let window = CurrentThreadWindow::open();
        let bytes = write_live(&records, level);
        let cost = window.close();
        println!(
            "level={level:?} frames={} payload_bytes={payload} stored_bytes={} allocations_per_frame={:.2} requested_bytes_per_frame={:.0}",
            records.len(),
            bytes.len(),
            cost.allocations as f64 / records.len() as f64,
            cost.requested_bytes as f64 / records.len() as f64,
        );
        let name = level.map_or_else(|| "plain".to_owned(), |level| format!("zstd{level}"));
        group.bench_function(BenchmarkId::from_parameter(name), |b| {
            b.iter(|| black_box(write_live(black_box(&records), level)));
        });
    }
    for level in [3, 12] {
        let window = CurrentThreadWindow::open();
        black_box(one_shot_frames(&records, level));
        let cost = window.close();
        println!(
            "one_shot_per_frame_compressor level={level} allocations_per_frame={:.2} requested_bytes_per_frame={:.0}",
            cost.allocations as f64 / records.len() as f64,
            cost.requested_bytes as f64 / records.len() as f64,
        );
    }
    group.finish();
}

/// Stored size of short text records written as one blob frame each, against
/// packs holding a fixed number of records. Stored sizes are deterministic;
/// timing is report-only and affected by host load.
fn live_packs(bench: &mut Bench) {
    let records = log_records(4000);
    let payload: u64 = records.iter().map(|record| record.len() as u64).sum();
    let mut group = bench.benchmark_group("gts_v2_live_packs");
    group.throughput(Throughput::Bytes(payload));
    let blobs = write_blob_per_record(&records);
    println!(
        "blob_per_record payload_bytes={payload} stored_bytes={}",
        blobs.len()
    );
    group.bench_function(BenchmarkId::from_parameter("blob_per_record"), |b| {
        b.iter(|| black_box(write_blob_per_record(black_box(&records))));
    });
    for per_pack in [16_usize, 256, 4096] {
        let bytes = write_packs(&records, per_pack);
        println!(
            "records_per_pack={per_pack} payload_bytes={payload} stored_bytes={}",
            bytes.len()
        );
        group.bench_function(BenchmarkId::from_parameter(per_pack), |b| {
            b.iter(|| black_box(write_packs(black_box(&records), per_pack)));
        });
    }
    group.finish();
}

fn write_blob_per_record(records: &[Vec<u8>]) -> Vec<u8> {
    let mut writer = SegmentWriter::new_live(Vec::new()).unwrap();
    for record in records {
        writer.add_blob(record, Some("text/plain")).unwrap();
    }
    writer.add_commit().unwrap();
    writer.into_inner()
}

/// Writes `records` in packs of `per_pack` members, each pack's target being
/// exactly its members' byte total.
fn write_packs(records: &[Vec<u8>], per_pack: usize) -> Vec<u8> {
    let mut writer = SegmentWriter::new_live(Vec::new()).unwrap();
    for batch in records.chunks(per_pack) {
        let members: Vec<PackMember<'_>> = batch
            .iter()
            .map(|record| PackMember::Blob {
                bytes: record,
                media_type: Some("text/plain"),
            })
            .collect();
        let target = batch.iter().map(Vec::len).sum::<usize>();
        writer
            .add_pack(&members, NonZeroUsize::new(target).unwrap())
            .unwrap();
    }
    writer.add_commit().unwrap();
    writer.into_inner()
}

const LIVE_BATCH: usize = 1000;

/// A fixed vocabulary of subjects, predicates, objects and graphs, and the
/// deterministic choice of one of each for a row.
struct LogVocabulary {
    iris: Vec<String>,
}

impl LogVocabulary {
    const SUBJECTS: usize = 64;
    const PREDICATES: usize = 24;
    const OBJECTS: usize = 64;
    const GRAPHS: usize = 8;

    fn new() -> Self {
        let kinds = [
            ("s", Self::SUBJECTS),
            ("p", Self::PREDICATES),
            ("o", Self::OBJECTS),
            ("g", Self::GRAPHS),
        ];
        let iris = kinds
            .iter()
            .flat_map(|&(kind, count)| {
                (0..count).map(move |index| format!("https://example.org/{kind}/{index}"))
            })
            .collect();
        Self { iris }
    }

    /// Indexes into `iris` of the subject, predicate, object and graph of a row.
    fn row(row: usize) -> [usize; 4] {
        let mix = row.wrapping_mul(purrdf_hash::mix::GOLDEN_GAMMA as usize) >> 7;
        [
            mix % Self::SUBJECTS,
            Self::SUBJECTS + (mix / 7) % Self::PREDICATES,
            Self::SUBJECTS + Self::PREDICATES + (mix / 131) % Self::OBJECTS,
            Self::SUBJECTS + Self::PREDICATES + Self::OBJECTS + (mix / 4099) % Self::GRAPHS,
        ]
    }

    fn count(&self) -> usize {
        self.iris.len()
    }
}

fn write_rows_with_table(vocabulary: &LogVocabulary, rows: usize) -> u64 {
    let bound = TermTableBound::new(
        NonZeroUsize::new(1 << 16).unwrap(),
        NonZeroUsize::new(1 << 26).unwrap(),
    );
    let mut writer = SegmentWriter::new_live(CountingSink::default())
        .unwrap()
        .with_term_table(bound)
        .unwrap();
    let mut lines = Vec::with_capacity(LIVE_BATCH);
    for row in 0..rows {
        let [s, p, o, g] = LogVocabulary::row(row).map(|index| {
            writer
                .intern_term(&LiveTerm::Iri(&vocabulary.iris[index]))
                .unwrap()
        });
        lines.push(LiveLine::Quad([s, p, o], Some(g)));
        if lines.len() == LIVE_BATCH {
            writer.add_lines(&lines).unwrap();
            lines.clear();
        }
    }
    writer.add_lines(&lines).unwrap();
    black_box(writer.add_commit().unwrap());
    writer.into_inner().bytes()
}

/// The same rows appended one fold per batch, so each call defines the terms
/// its fold holds.
fn write_rows_by_fold(vocabulary: &LogVocabulary, rows: usize) -> u64 {
    let mut writer = SegmentWriter::new_live(CountingSink::default()).unwrap();
    let mut row = 0;
    while row < rows {
        let mut fold = RdfFold::default();
        let ids: Vec<_> = vocabulary
            .iris
            .iter()
            .map(|iri| fold.intern_term(Term::Iri(Cow::Borrowed(iri))).unwrap())
            .collect();
        for _ in 0..LIVE_BATCH.min(rows - row) {
            let [s, p, o, g] = LogVocabulary::row(row).map(|index| ids[index]);
            fold.add_line(Line::Quad([s, p, o], Some(g))).unwrap();
            row += 1;
        }
        writer.add_rdf(&fold).unwrap();
    }
    black_box(writer.add_commit().unwrap());
    writer.into_inner().bytes()
}

// Stored bytes and allocation counts are deterministic. Timing is report-only
// and is affected by host load.
fn live_term_table(bench: &mut Bench) {
    let vocabulary = LogVocabulary::new();
    let mut group = bench.benchmark_group("gts_v2_live_term_table");
    for rows in [20_000_usize, 200_000, 2_000_000, 8_000_000] {
        let window = CurrentThreadWindow::open();
        let stored = write_rows_with_table(&vocabulary, rows);
        let cost = window.close();
        println!(
            "table rows={rows} vocabulary_terms={} stored_bytes={stored} stored_bytes_per_row={:.2} peak_working_bytes={} allocations={} requested_bytes={}",
            vocabulary.count(),
            stored as f64 / rows as f64,
            cost.peak_working_bytes,
            cost.allocations,
            cost.requested_bytes
        );
        if rows <= 200_000 {
            let window = CurrentThreadWindow::open();
            let stored = write_rows_by_fold(&vocabulary, rows);
            let cost = window.close();
            println!(
                "fold_per_batch rows={rows} batch={LIVE_BATCH} stored_bytes={stored} stored_bytes_per_row={:.2} peak_working_bytes={} allocations={}",
                stored as f64 / rows as f64,
                cost.peak_working_bytes,
                cost.allocations
            );
        }
    }
    group.throughput(Throughput::Elements(20_000));
    group.bench_function("table_20000_rows", |b| {
        b.iter(|| black_box(write_rows_with_table(black_box(&vocabulary), 20_000)));
    });
    group.bench_function("fold_per_batch_20000_rows", |b| {
        b.iter(|| black_box(write_rows_by_fold(black_box(&vocabulary), 20_000)));
    });
    group.finish();
}

bench_group!(
    benches,
    streaming_blob,
    forward_reader,
    forward_recovery,
    recipient_table,
    forward_sealed_rows,
    live_compression,
    live_packs,
    live_term_table
);
bench_main!(benches);
