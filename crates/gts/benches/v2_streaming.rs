// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Generation 2 streaming throughput and scratch allocation at different source read sizes.

use std::io::{self, Read};
use std::num::NonZeroUsize;

use purrdf_alloc_probe::{CountingAllocator, CurrentThreadWindow};
use purrdf_gts::v2::{SegmentWriter, ValueName};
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

bench_group!(benches, streaming_blob);
bench_main!(benches);
