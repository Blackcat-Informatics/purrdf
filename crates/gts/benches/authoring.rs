// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

// Bench targets are not public API, so the workspace `missing_docs` lint is
// not asked of their items.
#![allow(missing_docs)]

//! GTS authoring and reader hot-path benchmarks.
//!
//! Report-only, `cargo bench -p purrdf-gts` (the `make bench` lane). This keeps
//! the core container work measurable: rsyncable zstd block compression,
//! `.nq.gz` transport decoding and gzip encoding, and deterministic snapshot
//! emission over a representative folded graph.
//! Reader cases vary blob count independently of payload size and compare
//! standalone decryption with encrypted frame streaming. Allocation counters
//! report cumulative traffic on the calling thread, not peak memory, unless
//! noted otherwise at the probe: `read`'s full fold always reaches
//! `reader::parallel_content_ids`'s `purrdf_par::map` (every segment's frame
//! ids are hashed in parallel, unconditionally, not just above a segment-count
//! threshold), so that one probe uses a [`purrdf_alloc_probe::WholeProcessWindow`]
//! instead — a per-thread window there would miss every worker's traffic and
//! report the parallel fold as nearly free. The streaming-sink reader
//! (`read_to_sink_with_options`) never reaches the pool: it walks frames one at a
//! time on the calling thread, so its probes stay per-thread.

use purrdf_alloc_probe::{CountingAllocator, CurrentThreadWindow, WholeProcessWindow};
use purrdf_ed25519::SigningKey;
use purrdf_lex::cbor::Value;
use purrdf_testkit::bench::{
    BatchSize, Bench, BenchmarkId, Throughput, bench_group, bench_main, black_box,
};

use purrdf_gts::codec::{
    Codec, EncodeOptions, RsyncableLayout, decode_chain, encode_chain, encode_chain_with_layout,
};
use purrdf_gts::compact::{CompactionParams, DictPlan, DictStrategy, compact_streamable};
use purrdf_gts::mmr;
use purrdf_gts::model::{Graph, ReifierRow, Suppression, Term, TermKind};
use purrdf_gts::reader::{
    BlobPayload, ReadOptions, StreamingSink, read, read_to_sink_with_options,
};
use purrdf_gts::wire::{canonical, deterministic, encode};
use purrdf_gts::writer::{
    Encrypt0Options, FrameOptions, SnapshotOptions, Writer, digest_string, snapshot_from_graph,
};

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

const PAYLOAD_LEN: usize = 512 * 1024;
const ROWS: usize = 2_000;

// Canonical-author bench shape: enough quads that the per-element key sorts
// dominate, plus suppressions (each keyed by a canonical CBOR map) and blobs
// carrying `pub` metadata (media type / representation lookup per blob).
const CANONICAL_ROWS: usize = 4_000;
const CANONICAL_SUPPRESSIONS: usize = 400;
const CANONICAL_BLOBS: usize = 64;
const CANONICAL_BLOB_LEN: usize = 256;

// MMR root bench: a few thousand 32-byte frame ids, as a long segment's
// `index.mmr` footer would commit.
const MMR_FRAME_IDS: usize = 4_096;

// Verify-bench container shape: a multi-segment `cat` file whose integrity
// checks are dominated by BLAKE3 content-id and blob-digest work. Roughly
// 4 segments x (4 x 2 MiB blobs + 256 term frames) ~= 32 MiB — big enough to
// exercise the parallel paths, small enough for CI-adjacent runs.
const VERIFY_SEGMENTS: usize = 4;
const VERIFY_BLOBS_PER_SEGMENT: usize = 4;
const VERIFY_BLOB_LEN: usize = 2 * 1024 * 1024;
const VERIFY_TERM_FRAMES_PER_SEGMENT: usize = 256;

fn deterministic_payload(len: usize) -> Vec<u8> {
    seeded_payload(len, 0)
}

fn seeded_payload(len: usize, seed: usize) -> Vec<u8> {
    (0..len)
        .map(|idx| {
            let value = idx
                .wrapping_mul(31)
                .wrapping_add(idx / 7)
                .wrapping_add(seed.wrapping_mul(131));
            value as u8
        })
        .collect()
}

fn iri(value: impl Into<String>) -> Term {
    Term {
        kind: TermKind::Iri,
        value: Some(value.into()),
        datatype: None,
        lang: None,
        direction: None,
        reifier: None,
        triple: None,
    }
}

fn literal(value: impl Into<String>, datatype: usize) -> Term {
    Term {
        kind: TermKind::Literal,
        value: Some(value.into()),
        datatype: Some(datatype),
        lang: None,
        direction: None,
        reifier: None,
        triple: None,
    }
}

fn graph_with_quads(rows: usize) -> Graph {
    let mut graph = Graph::default();
    let p = graph.terms.len();
    graph.terms.push(iri("http://example.org/p"));
    let datatype = graph.terms.len();
    graph
        .terms
        .push(iri("http://www.w3.org/2001/XMLSchema#integer"));
    let g = graph.terms.len();
    graph.terms.push(iri("http://example.org/g"));

    for idx in 0..rows {
        let s = graph.terms.len();
        graph.terms.push(iri(format!("http://example.org/s{idx}")));
        let o = graph.terms.len();
        graph.terms.push(literal(idx.to_string(), datatype));
        graph.quads.push((s, p, o, (idx % 5 == 0).then_some(g)));
    }
    graph
}

/// A folded graph shaped for the canonical `Writer::deterministic` path:
/// quads (some in a named graph), quad/term suppressions with reasons and
/// actors, and content-addressed blobs that all carry `mt`/`rep` metadata.
fn canonical_graph() -> Graph {
    let mut graph = graph_with_quads(CANONICAL_ROWS);
    let by = graph.terms.len();
    graph.terms.push(iri("http://example.org/auditor"));
    for idx in 0..CANONICAL_SUPPRESSIONS {
        let (s, p, o, _) = graph.quads[(idx * 7) % graph.quads.len()];
        let target = if idx % 3 == 0 {
            Value::Map(vec![
                ("kind".into(), "term".into()),
                ("id".into(), Value::from(s as u64)),
            ])
        } else {
            Value::Map(vec![
                ("kind".into(), "quad".into()),
                (
                    "q".into(),
                    Value::Array(vec![
                        Value::from(s as u64),
                        Value::from(p as u64),
                        Value::from(o as u64),
                    ]),
                ),
            ])
        };
        graph.suppressions.push(Suppression {
            targets: vec![target],
            reason: (idx % 2 == 0).then(|| format!("retracted claim {idx}")),
            by: (idx % 4 != 0).then_some(by),
        });
    }
    for idx in 0..CANONICAL_BLOBS {
        let data = seeded_payload(CANONICAL_BLOB_LEN, idx + 1);
        let digest = digest_string(&data);
        graph.set_blob_meta(
            digest.clone(),
            Value::Map(vec![
                ("mt".into(), "application/octet-stream".into()),
                ("rep".into(), format!("blob-{idx}").into()),
            ]),
        );
        graph.set_blob(digest, data);
    }
    graph
}

/// `Writer::deterministic` over the canonical graph: term remap (identity
/// keys + nesting depth), the cached-key quad/suppression sorts, and the
/// per-blob metadata lookup. Report-only.
fn bench_canonical_authoring(c: &mut Bench) {
    let graph = canonical_graph();
    let window = CurrentThreadWindow::open();
    let bytes = Writer::deterministic(&graph, "bench")
        .expect("canonical author")
        .into_bytes();
    let alloc = window.close();
    println!(
        "[gts_authoring] canonical author: {} bytes out; allocations={} bytes={}",
        bytes.len(),
        alloc.allocations,
        alloc.requested_bytes
    );

    let mut group = c.benchmark_group("gts_authoring");
    group.throughput(Throughput::Elements(CANONICAL_ROWS as u64));
    group.bench_function("canonical_author_4k_quads_suppressions_blobs", |bencher| {
        bencher.iter(|| {
            let bytes = Writer::deterministic(black_box(&graph), black_box("bench"))
                .expect("canonical author")
                .into_bytes();
            black_box(bytes);
        });
    });
    group.finish();
}

/// `mmr::root` over a long frame-id list (the peaks-only fold). Report-only.
fn bench_mmr_root(c: &mut Bench) {
    let frame_ids: Vec<Vec<u8>> = (0..MMR_FRAME_IDS)
        .map(|idx| seeded_payload(32, idx))
        .collect();
    let window = CurrentThreadWindow::open();
    let root = mmr::root(&frame_ids);
    let alloc = window.close();
    println!(
        "[gts_mmr] root over {MMR_FRAME_IDS} frame ids: {} bytes; allocations={} bytes={}",
        root.len(),
        alloc.allocations,
        alloc.requested_bytes
    );

    let mut group = c.benchmark_group("gts_mmr");
    group.throughput(Throughput::Elements(MMR_FRAME_IDS as u64));
    group.bench_function("root_4k_frame_ids", |bencher| {
        bencher.iter(|| {
            let root = mmr::root(black_box(&frame_ids));
            black_box(root);
        });
    });
    group.finish();
}

/// Matched schedules publish once at count zero and after each appended id.
fn incremental_publications(frame_ids: &[Vec<u8>]) -> Vec<u8> {
    let mut frontier = mmr::MmrPeaks::default();
    let mut published = black_box(frontier.root());
    for frame_id in frame_ids {
        frontier
            .push(black_box(frame_id))
            .expect("benchmark count fits");
        published = black_box(frontier.root());
    }
    published
}

/// The batch control rehashes the same prefixes on the same publication schedule.
fn batch_publications(frame_ids: &[Vec<u8>]) -> Vec<u8> {
    let mut published = black_box(mmr::root(&[]));
    for count in 1..=frame_ids.len() {
        published = black_box(mmr::root(black_box(&frame_ids[..count])));
    }
    published
}

/// Append carry boundaries, roots from retained peaks and complete tail publication.
fn bench_mmr_incremental(c: &mut Bench) {
    let frame_ids: Vec<Vec<u8>> = (0..=MMR_FRAME_IDS)
        .map(|index| seeded_payload(32, index))
        .collect();
    let mut group = c.benchmark_group("gts_mmr_incremental");
    group.throughput(Throughput::Elements(1));
    for count in [0, 31, 32, 1023, 1024, 4095, 4096] {
        let mut frontier = mmr::MmrPeaks::default();
        for frame_id in &frame_ids[..count] {
            frontier.push(frame_id).expect("fixture count fits");
        }
        let window = CurrentThreadWindow::open();
        let root = frontier.root();
        let root_alloc = window.close();
        assert_eq!(root, mmr::root(&frame_ids[..count]));
        let mut appended = frontier.clone();
        let window = CurrentThreadWindow::open();
        appended.push(&frame_ids[count]).expect("one append fits");
        let append_alloc = window.close();
        assert_eq!(appended.root(), mmr::root(&frame_ids[..=count]));
        println!(
            "[gts_mmr_incremental] count={count} peaks={} append_allocations={} append_bytes={} root_allocations={} root_bytes={}",
            frontier.peaks().len(),
            append_alloc.allocations,
            append_alloc.requested_bytes,
            root_alloc.allocations,
            root_alloc.requested_bytes
        );
        group.bench_with_input(
            BenchmarkId::new("append", count),
            &frontier,
            |bencher, state| {
                // Each iteration starts from the same count. Clone/setup and state
                // destruction are outside the timed region; only push is measured.
                bencher.iter_batched_ref(
                    || state.clone(),
                    |state| {
                        state
                            .push(black_box(&frame_ids[count]))
                            .expect("append fits");
                    },
                    BatchSize::SmallInput,
                );
            },
        );
        group.bench_with_input(
            BenchmarkId::new("root_from_peaks", count),
            &frontier,
            |bencher, state| {
                bencher.iter(|| black_box(state).root());
            },
        );
    }
    for count in [64, 1024] {
        let ids = &frame_ids[..count];
        let window = CurrentThreadWindow::open();
        let incremental = incremental_publications(ids);
        let incremental_alloc = window.close();
        let window = CurrentThreadWindow::open();
        let batch = batch_publications(ids);
        let batch_alloc = window.close();
        assert_eq!(
            incremental, batch,
            "identical tail and publication schedule"
        );
        assert_eq!(incremental, mmr::root(ids));
        println!(
            "[gts_mmr_incremental] tail={count} publications={} incremental_allocations={} incremental_bytes={} batch_allocations={} batch_bytes={}",
            count + 1,
            incremental_alloc.allocations,
            incremental_alloc.requested_bytes,
            batch_alloc.allocations,
            batch_alloc.requested_bytes
        );
        group.throughput(Throughput::Elements((count + 1) as u64));
        group.bench_with_input(
            BenchmarkId::new("incremental_publications", count),
            &ids,
            |bencher, ids| {
                bencher.iter(|| incremental_publications(black_box(ids)));
            },
        );
        group.bench_with_input(
            BenchmarkId::new("batch_publications", count),
            &ids,
            |bencher, ids| {
                bencher.iter(|| batch_publications(black_box(ids)));
            },
        );
    }
    group.finish();
}

fn bench_rsyncable_zstd(c: &mut Bench) {
    let payload = deterministic_payload(PAYLOAD_LEN);
    let chain = vec!["zstd-rsyncable".to_string()];

    let mut group = c.benchmark_group("gts_codec");
    group.throughput(Throughput::Bytes(payload.len() as u64));
    group.bench_function("zstd_rsyncable_512k", |bencher| {
        bencher.iter(|| {
            let encoded = encode_chain(black_box(&chain), black_box(&payload)).expect("encode");
            black_box(encoded);
        });
    });
    group.finish();
}

/// A compressible multi-MiB N-Quads-like payload whose subjects and objects
/// recur at distances far beyond one 64 KiB unit, so unit size and window both
/// have something to find. Report-only: stored sizes are exact and
/// deterministic; the timings are orientation, never a gate.
fn long_range_payload(len: usize) -> Vec<u8> {
    use std::fmt::Write as _;

    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let mut text = String::with_capacity(len + 256);
    while text.len() < len {
        let (s, p, o) = (next() % 30_011, next() % 23, next() % 60_013);
        writeln!(
            text,
            "<http://example.org/subject/{s}> <http://example.org/predicate/{p}> \"object number {o} of the corpus\" ."
        )
        .expect("writing to a String cannot fail");
    }
    text.truncate(len);
    text.into_bytes()
}

fn bench_rsyncable_layout(c: &mut Bench) {
    const LEN: usize = 8 << 20;
    let payload = long_range_payload(LEN);
    let chain = vec!["zstd-rsyncable".to_string()];
    let codecs = [Codec::new("zstd-rsyncable", "compress")];
    let layouts: [(&str, RsyncableLayout); 5] = [
        ("unit_64k_default", RsyncableLayout::default()),
        (
            "unit_1m",
            RsyncableLayout::default().with_unit(1 << 20).expect("unit"),
        ),
        (
            "unit_4m",
            RsyncableLayout::default().with_unit(4 << 20).expect("unit"),
        ),
        (
            "unit_64k_window_27",
            RsyncableLayout::default()
                .with_window_log(27)
                .expect("window"),
        ),
        (
            "unit_4m_window_27",
            RsyncableLayout::default()
                .with_unit(4 << 20)
                .and_then(|layout| layout.with_window_log(27))
                .expect("layout"),
        ),
    ];

    let mut group = c.benchmark_group("gts_rsyncable_layout");
    group.throughput(Throughput::Bytes(payload.len() as u64));
    for (name, layout) in layouts {
        let stored = encode_chain_with_layout(&chain, &payload, EncodeOptions::default(), layout)
            .expect("encode");
        println!(
            "[gts_rsyncable_layout] {name}: input {} B stored {} B",
            payload.len(),
            stored.len()
        );
        group.bench_function(BenchmarkId::new("encode", name), |bencher| {
            bencher.iter(|| {
                black_box(
                    encode_chain_with_layout(
                        black_box(&chain),
                        black_box(&payload),
                        EncodeOptions::default(),
                        layout,
                    )
                    .expect("encode"),
                )
            });
        });
        group.bench_function(BenchmarkId::new("decode", name), |bencher| {
            bencher.iter(|| {
                black_box(decode_chain(black_box(&codecs), black_box(&stored)).expect("decode"))
            });
        });
    }
    group.finish();
}

/// A `.nq.gz` input: deterministic N-Quads, gzipped, decoded through the
/// transport layer both buffered (`decode_transport`) and streamed
/// (`transport_reader` drained in 64 KiB reads), plus the `gzip` transform's
/// encode. Report-only.
fn bench_transport_nq_gz(c: &mut Bench) {
    use std::fmt::Write as _;
    use std::io::Read as _;

    use purrdf_gts::transport::{TransportEncoding, decode_transport, transport_reader};

    let mut nquads = String::with_capacity(4 << 20);
    let mut row = 0u64;
    while nquads.len() < 4 << 20 {
        writeln!(
            nquads,
            "<http://example.org/s{}> <http://example.org/p{}> \"value {}\" <http://example.org/g{}> .",
            row % 9973,
            row % 17,
            row,
            row % 5
        )
        .expect("writing to a String cannot fail");
        row += 1;
    }
    let payload = nquads.into_bytes();
    let framed = encode_chain(&["gzip".to_string()], &payload).expect("gzip encode");

    let mut group = c.benchmark_group("gts_transport");
    group.throughput(Throughput::Bytes(payload.len() as u64));
    group.bench_function("nq_gz_decode_buffered_4m", |bencher| {
        bencher.iter(|| {
            let decoded =
                decode_transport(black_box(&framed), TransportEncoding::Gzip).expect("decode");
            black_box(decoded);
        });
    });
    group.bench_function("nq_gz_decode_streamed_4m", |bencher| {
        let mut buf = vec![0u8; 64 * 1024];
        bencher.iter(|| {
            let mut reader =
                transport_reader(black_box(framed.as_slice()), Some(TransportEncoding::Gzip))
                    .expect("reader");
            let mut total = 0usize;
            loop {
                let n = reader.read(&mut buf).expect("read");
                if n == 0 {
                    break;
                }
                total += n;
            }
            black_box(total);
        });
    });
    group.bench_function("nq_gz_encode_4m", |bencher| {
        let chain = vec!["gzip".to_string()];
        bencher.iter(|| {
            let encoded = encode_chain(black_box(&chain), black_box(&payload)).expect("encode");
            black_box(encoded);
        });
    });
    group.finish();
}

fn bench_snapshot_authoring(c: &mut Bench) {
    let graph = graph_with_quads(ROWS);
    let payload = graph.snapshot_payload();
    let window = CurrentThreadWindow::open();
    let legacy = encode(&deterministic(&payload));
    let legacy_alloc = window.close();
    let window = CurrentThreadWindow::open();
    let borrowed = canonical(&payload);
    let borrowed_alloc = window.close();
    assert_eq!(
        borrowed, legacy,
        "borrowed canonical bytes must match oracle"
    );
    println!(
        "[gts_authoring] canonical snapshot: recursive allocations={} bytes={}; borrowed allocations={} bytes={}",
        legacy_alloc.allocations,
        legacy_alloc.requested_bytes,
        borrowed_alloc.allocations,
        borrowed_alloc.requested_bytes
    );

    let mut group = c.benchmark_group("gts_authoring");
    group.throughput(Throughput::Elements(ROWS as u64));
    group.bench_function("snapshot_2k_quads", |bencher| {
        bencher.iter(|| {
            let bytes = snapshot_from_graph(
                black_box(&graph),
                black_box("bench"),
                SnapshotOptions::default(),
            )
            .expect("snapshot");
            black_box(bytes);
        });
    });
    group.finish();
}

/// Author a synthetic multi-segment container (§3.1 `cat` composition) with
/// sizeable inline blobs and a long per-segment frame chain.
fn verify_container() -> Vec<u8> {
    let mut data = Vec::new();
    for segment in 0..VERIFY_SEGMENTS {
        let mut writer = Writer::new("generic");
        for frame in 0..VERIFY_TERM_FRAMES_PER_SEGMENT {
            writer.add_terms(&[iri(format!("http://example.org/s{segment}/t{frame}"))]);
        }
        for blob in 0..VERIFY_BLOBS_PER_SEGMENT {
            let payload = seeded_payload(
                VERIFY_BLOB_LEN,
                segment * VERIFY_BLOBS_PER_SEGMENT + blob + 1,
            );
            writer.add_blob_owned(payload, Some("application/octet-stream"), None);
        }
        writer.add_index_with_mmr();
        data.extend_from_slice(&writer.into_bytes());
    }
    data
}

fn bench_verify(c: &mut Bench) {
    let data = verify_container();

    let mut group = c.benchmark_group("gts_verify");
    group.throughput(Throughput::Bytes(data.len() as u64));
    group.sample_size(10);
    group.bench_function("read_multisegment_32mib", |bencher| {
        bencher.iter(|| {
            let graph = read(black_box(&data), true, None);
            assert!(graph.diagnostics.is_empty(), "container must verify clean");
            black_box(graph);
        });
    });
    group.finish();
}

#[derive(Default)]
struct ReaderSink {
    blobs: usize,
    bytes: usize,
}

impl StreamingSink for ReaderSink {
    fn blob_payload(&mut self, payload: BlobPayload<'_>) {
        self.blobs += 1;
        self.bytes += payload.bytes.len();
    }
}

fn read_blob_stream(data: &[u8], options: ReadOptions<'_>) -> ReaderSink {
    let mut sink = ReaderSink::default();
    let result = read_to_sink_with_options(data, options, &mut sink);
    assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
    sink
}

struct PayloadCheck<'a>(&'a [u8]);

impl StreamingSink for PayloadCheck<'_> {
    fn blob_payload(&mut self, payload: BlobPayload<'_>) {
        let bytes = payload
            .bytes
            .chunks()
            .expect("streamed plaintext must be present");
        assert_eq!(bytes.byte_len(), self.0.len(), "streamed plaintext length");
        let mut offset = 0;
        for chunk in bytes {
            assert_eq!(
                chunk,
                &self.0[offset..offset + chunk.len()],
                "streamed plaintext must match"
            );
            offset += chunk.len();
        }
    }
}

fn many_blob_container(count: usize, metadata: bool) -> Vec<u8> {
    let mut writer = Writer::new("generic");
    for index in 0..count {
        let mut payload = deterministic_payload(256);
        // Keep every blob unique even beyond the payload generator's byte period.
        payload[..8].copy_from_slice(&(index as u64).to_le_bytes());
        if metadata {
            writer.add_blob_owned(payload, Some("application/octet-stream"), None);
        } else {
            writer.add_frame("blob", None, Some(payload), None, None);
        }
    }
    writer.into_bytes()
}

fn bench_reader_scaling(c: &mut Bench) {
    let mut group = c.benchmark_group("gts_reader_scaling");
    group.sample_size(10);
    for count in [1, 4, 16, 256, 1024, 4096, 16384] {
        group.throughput(Throughput::Elements(count as u64));
        for metadata in [false, true] {
            let data = many_blob_container(count, metadata);
            let label = if metadata { "metadata" } else { "plain" };
            let window = CurrentThreadWindow::open();
            let sink = read_blob_stream(&data, ReadOptions::new(true, None));
            let allocated = window.close();
            assert_eq!((sink.blobs, sink.bytes), (count, count * 256));
            println!(
                "[gts_reader] stream_{label}/{count}: encoded={} allocations={} allocated_bytes={}",
                data.len(),
                allocated.allocations,
                allocated.requested_bytes
            );
            group.bench_with_input(
                BenchmarkId::new(format!("stream_{label}"), count),
                &data,
                |bencher, data| {
                    bencher.iter(|| {
                        black_box(read_blob_stream(
                            black_box(data),
                            ReadOptions::new(true, None),
                        ))
                    });
                },
            );
            // `read` always folds through `reader::parallel_content_ids`, which
            // hashes every frame's content id via `purrdf_par::map`
            // unconditionally (not gated on segment count or a content-key
            // resolver) — so this probe MUST be a `WholeProcessWindow`. A
            // `CurrentThreadWindow` here would miss every worker thread's
            // traffic and report the fold as far cheaper than it is.
            let window = WholeProcessWindow::open();
            let graph = read(&data, true, None);
            let allocated = window.close();
            assert!(graph.diagnostics.is_empty(), "{:?}", graph.diagnostics);
            assert_eq!(graph.blobs.len(), count);
            println!(
                "[gts_reader] fold_{label}/{count}: encoded={} allocations={} allocated_bytes={}",
                data.len(),
                allocated.allocations,
                allocated.requested_bytes
            );
            group.bench_with_input(
                BenchmarkId::new(format!("fold_{label}"), count),
                &data,
                |bencher, data| {
                    bencher.iter(|| {
                        let graph = read(black_box(data), true, None);
                        assert!(graph.diagnostics.is_empty(), "{:?}", graph.diagnostics);
                        black_box(graph)
                    });
                },
            );
        }
    }
    group.finish();
}

fn bench_reader_union(c: &mut Bench) {
    let mut group = c.benchmark_group("gts_reader_union");
    group.sample_size(10);
    for per_segment in [256, 4096] {
        let count = per_segment * 4;
        let mut data = Vec::new();
        for segment in 0..4 {
            let mut writer = Writer::new("generic");
            for index in 0..per_segment {
                let mut payload = deterministic_payload(256);
                let identity = (segment * per_segment + index) as u64;
                payload[..8].copy_from_slice(&identity.to_le_bytes());
                writer.add_blob_owned(payload, Some("application/octet-stream"), None);
            }
            data.extend(writer.into_bytes());
        }
        let graph = read(&data, true, None);
        assert!(graph.diagnostics.is_empty(), "{:?}", graph.diagnostics);
        assert_eq!(
            graph.blobs.len(),
            count,
            "all segment blobs must be distinct"
        );
        assert_eq!(graph.blob_meta.len(), count, "every blob retains metadata");
        assert_eq!(graph.segment_heads.len(), 4, "all segments must be folded");
        drop(graph);
        group.throughput(Throughput::Elements(count as u64));
        group.bench_with_input(
            BenchmarkId::new("metadata_4_segments", count),
            &data,
            |bencher, data| {
                bencher.iter(|| black_box(read(black_box(data), true, None)));
            },
        );
    }
    group.finish();
}

/// A segment of `count` reified statements, written as an RDF 1.2 exporter
/// writes them: per statement a subject, a literal object, a self-describing
/// triple term (`tt`) and a reifier, then a `reifies` row binding the reifier,
/// in frames of 1,000 statements.
fn reified_statement_container(count: usize) -> Vec<u8> {
    let mut writer = Writer::new("generic");
    writer.add_terms(&[Term::iri("https://example.org/p")]);
    let predicate = 0;
    let mut next = 1;
    for start in (0..count).step_by(1_000) {
        let mut terms = Vec::new();
        let mut rows = Vec::new();
        for index in start..count.min(start + 1_000) {
            let (subject, object, reifier) = (next, next + 1, next + 3);
            terms.push(Term::iri(format!("https://example.org/s{index}")));
            terms.push(Term::literal(format!("statement {index}"), None));
            terms.push(Term {
                kind: TermKind::Triple,
                value: None,
                datatype: None,
                lang: None,
                direction: None,
                reifier: None,
                triple: Some((subject, predicate, object)),
            });
            terms.push(Term::blank(format!("r{index}")));
            rows.push((reifier, (subject, predicate, object), None));
            next += 4;
        }
        writer.add_terms(&terms);
        writer.add_reifies(&rows);
    }
    writer.into_bytes()
}

#[derive(Default)]
struct ReifierCount(usize);

impl StreamingSink for ReifierCount {
    fn reifier(&mut self, _segment_index: u64, _reifier: ReifierRow) {
        self.0 += 1;
    }
}

/// Folding cost per `reifies` row must not grow with the segment: each row's
/// recursive-binding check, first-binding lookup and duplicate check are
/// indexed, so time per element stays flat across these sizes.
fn bench_reader_reifiers(c: &mut Bench) {
    let mut group = c.benchmark_group("gts_reader_reifiers");
    group.sample_size(10);
    for count in [1_024, 4_096, 16_384] {
        let data = reified_statement_container(count);
        let graph = read(&data, true, None);
        assert!(graph.diagnostics.is_empty(), "{:?}", graph.diagnostics);
        assert_eq!(graph.reifiers.len(), count);
        drop(graph);
        group.throughput(Throughput::Elements(count as u64));
        group.bench_with_input(BenchmarkId::new("fold", count), &data, |bencher, data| {
            bencher.iter(|| black_box(read(black_box(data), true, None)));
        });
        group.bench_with_input(BenchmarkId::new("stream", count), &data, |bencher, data| {
            bencher.iter(|| {
                let mut sink = ReifierCount::default();
                let result = read_to_sink_with_options(
                    black_box(data),
                    ReadOptions::new(true, None),
                    &mut sink,
                );
                assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
                assert_eq!(sink.0, count);
                black_box(sink)
            });
        });
    }
    group.finish();
}

fn bench_reader_decryption(c: &mut Bench) {
    use purrdf_gts::cose::{decrypt0, encrypt0};

    let mut key = [0; 32];
    getrandom::fill(&mut key).expect("benchmark encryption randomness");
    let resolve = |kid: &str| (kid == "reader-benchmark").then_some(key);
    let mut group = c.benchmark_group("gts_reader_decryption");
    group.sample_size(10);
    for (index, length) in [256, 65536, 1_048_576].into_iter().enumerate() {
        let plaintext = deterministic_payload(length);
        let iv = [u8::try_from(index).unwrap(); 12];
        let envelope = encrypt0(&plaintext, "reader-benchmark", &key, &iv);
        let mut writer = Writer::new("generic");
        writer
            .add_frame_with_options(
                "blob",
                FrameOptions {
                    raw: Some(plaintext.clone()),
                    encrypt: Some(Encrypt0Options {
                        kid: "reader-benchmark".into(),
                        key,
                        iv,
                    }),
                    ..FrameOptions::default()
                },
            )
            .unwrap();
        let container = writer.into_bytes();
        // Check exact streaming output outside timing and allocation measurement.
        let result = read_to_sink_with_options(
            &container,
            ReadOptions::new(true, None).with_content_key(&resolve),
            &mut PayloadCheck(&plaintext),
        );
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        group.throughput(Throughput::Bytes(length as u64));
        let window = CurrentThreadWindow::open();
        let opened = decrypt0(&envelope, resolve).unwrap();
        assert_eq!(opened, plaintext);
        let allocated = window.close();
        println!(
            "[gts_decryption] standalone/{length}: allocations={} allocated_bytes={} returned_capacity={}",
            allocated.allocations,
            allocated.requested_bytes,
            opened.capacity()
        );
        drop(opened);
        group.bench_with_input(
            BenchmarkId::new("standalone", length),
            &envelope,
            |b, data| {
                b.iter(|| black_box(decrypt0(black_box(data), resolve).unwrap()));
            },
        );
        let window = CurrentThreadWindow::open();
        let sink = read_blob_stream(
            &container,
            ReadOptions::new(true, None).with_content_key(&resolve),
        );
        let allocated = window.close();
        assert_eq!((sink.blobs, sink.bytes), (1, length));
        println!(
            "[gts_decryption] stream/{length}: allocations={} allocated_bytes={}",
            allocated.allocations, allocated.requested_bytes
        );
        group.bench_with_input(BenchmarkId::new("stream", length), &container, |b, data| {
            b.iter(|| {
                black_box(read_blob_stream(
                    black_box(data),
                    ReadOptions::new(true, None).with_content_key(&resolve),
                ))
            });
        });
    }
    group.finish();
}

/// A fixed multi-blob source with repeated structure — the corpus a pack
/// dictionary strategy actually has something to train on (mirrors
/// `purrdf_gts::compact::tests::source_with_blobs`).
const DICT_BLOB_COUNT: u32 = 64;

fn dict_compaction_source() -> Vec<u8> {
    let mut w = Writer::new("purrdf.gts");
    for i in 0..DICT_BLOB_COUNT {
        let blob = format!(
            "<https://example.org/s{}> <https://example.org/p> \"claim {} about cats\" .\n",
            i % 37,
            i
        )
        .into_bytes();
        w.add_blob_owned(blob, Some("text/plain"), None);
    }
    w.into_bytes()
}

/// Streamable compaction with a FastCOVER-trained in-band pack dictionary
/// (GTS-SPEC §5 `"dct"`, §8.5 `zstd` `dct` parameter) — report-only, no
/// speedup assertion.
fn bench_dict_compaction(c: &mut Bench) {
    let source = dict_compaction_source();

    let mut group = c.benchmark_group("gts_compact");
    group.throughput(Throughput::Bytes(source.len() as u64));
    group.bench_function("trained_dict_64_blobs", |bencher| {
        bencher.iter(|| {
            let packed = compact_streamable(
                black_box(&source),
                CompactionParams {
                    timestamp: "2026-01-01T00:00:00Z",
                    seal_original: false,
                    plan: DictPlan::single(DictStrategy::Trained),
                    content_digest: None,
                    packaging_signer: (SigningKey::from_bytes(&[42u8; 32]), "bench".to_string()),
                },
            )
            .expect("trained-dict compaction succeeds");
            black_box(packed);
        });
    });
    group.finish();
}

bench_group!(
    benches,
    bench_rsyncable_zstd,
    bench_rsyncable_layout,
    bench_transport_nq_gz,
    bench_snapshot_authoring,
    bench_canonical_authoring,
    bench_mmr_root,
    bench_mmr_incremental,
    bench_verify,
    bench_dict_compaction,
    bench_reader_scaling,
    bench_reader_union,
    bench_reader_reifiers,
    bench_reader_decryption
);
bench_main!(benches);
