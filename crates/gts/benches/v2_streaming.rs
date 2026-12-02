// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Generation 2 streaming throughput and scratch allocation at different source read sizes.

use std::io::{self, Read};
use std::num::NonZeroUsize;

use purrdf_alloc_probe::{CountingAllocator, CurrentThreadWindow};
use purrdf_gts::v2::{
    Item, LinkState, ReadCapacity, SegmentWriter, ValueName,
    forward::{Event, ResultCursor, Stream},
};
use purrdf_testkit::bench::{Bench, BenchmarkId, Throughput, bench_group, bench_main, black_box};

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

bench_group!(benches, streaming_blob, forward_reader);
bench_main!(benches);
