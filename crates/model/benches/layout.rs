// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The cost of checked field access over a fixed state image against the
//! hand-written byte operation it replaces, and the one-time costs of
//! compiling a layout and opening an image. Report-only; not a gate.
//!
//! The pair layout holds 32 interleaved `i16`/`u16` pairs and a presence
//! bitmap in 132 bytes. The status layout packs 1000 two-bit codes in 256
//! bytes. Each checked write resolves nothing at run time: the field handle
//! is resolved once, as an application holds it.

#![allow(missing_docs)] // a bench target is not public API

use std::hint::black_box;

use purrdf_model::layout::{
    DictionarySpec, EntrySpec, Epoch, FieldSpec, InstanceId, KindSpec, Layout, LayoutSpec,
    PhysicalSpec, PlacementSpec, RegionSpec, SchemaSpec, SharedLayout, StateImage, Value,
};
use purrdf_testkit::bench::{BatchSize, Bench, bench_group, bench_main};

const INSTANCE: InstanceId = InstanceId([1; 16]);

fn place(field: u32, bit_offset: u64, stride_bits: u64) -> PlacementSpec {
    PlacementSpec {
        field,
        bit_offset,
        stride_bits,
        big_endian: false,
    }
}

fn pairs() -> LayoutSpec {
    LayoutSpec {
        schema: SchemaSpec {
            fields: vec![
                FieldSpec::new(
                    1,
                    "temperature".to_owned(),
                    KindSpec::Signed { bits: 16 },
                    Some(32),
                ),
                FieldSpec::new(
                    2,
                    "exposure".to_owned(),
                    KindSpec::Unsigned { bits: 16 },
                    Some(32),
                ),
                FieldSpec::new(
                    3,
                    "temperature-present".to_owned(),
                    KindSpec::Presence { of: 1 },
                    Some(32),
                ),
            ],
            records: vec![],
            dictionaries: vec![],
            tables: vec![],
        },
        physical: PhysicalSpec {
            size: 132,
            placements: vec![place(1, 0, 32), place(2, 16, 32), place(3, 1024, 0)],
            reserved: vec![],
        },
    }
}

fn status() -> LayoutSpec {
    LayoutSpec {
        schema: SchemaSpec {
            fields: vec![
                FieldSpec::new(
                    1,
                    "status".to_owned(),
                    KindSpec::Enum {
                        bits: 2,
                        dictionary: 1,
                    },
                    Some(1000),
                ),
                FieldSpec::new(
                    2,
                    "counter".to_owned(),
                    KindSpec::Unsigned { bits: 16 },
                    None,
                ),
            ],
            records: vec![],
            dictionaries: vec![DictionarySpec {
                id: 1,
                name: "state".to_owned(),
                entries: (0..4)
                    .map(|code| EntrySpec {
                        code,
                        name: format!("s{code}"),
                    })
                    .collect(),
            }],
            tables: vec![],
        },
        physical: PhysicalSpec {
            size: 256,
            placements: vec![place(1, 0, 0), place(2, 2000, 0)],
            reserved: vec![RegionSpec {
                bit_offset: 2016,
                bits: 32,
            }],
        },
    }
}

fn compile(c: &mut Bench) {
    let mut group = c.benchmark_group("layout-compile");
    group.bench_function("pairs-132", |b| {
        b.iter_batched(
            pairs,
            |spec| black_box(Layout::compile(spec).expect("valid")),
            BatchSize::SmallInput,
        );
    });
    group.bench_function("status-256", |b| {
        b.iter_batched(
            status,
            |spec| black_box(Layout::compile(spec).expect("valid")),
            BatchSize::SmallInput,
        );
    });
    group.finish();
}

fn exposure_write(c: &mut Bench) {
    let layout = Layout::compile_shared(pairs()).expect("valid");
    let exposure = layout.field(2).expect("declared");
    let temperature = layout.field(1).expect("declared");
    let mut image = StateImage::new(SharedLayout::clone(&layout), INSTANCE).expect("allocated");
    let mut raw = [0_u8; 132];
    let mut group = c.benchmark_group("layout-pairs-write");
    group.bench_function("checked-exposure", |b| {
        b.iter(|| {
            image
                .write(exposure, black_box(7), Some(Value::Unsigned(black_box(46))))
                .expect("in domain");
            black_box(&image);
        });
    });
    group.bench_function("checked-governed-temperature", |b| {
        b.iter(|| {
            image
                .write(
                    temperature,
                    black_box(7),
                    Some(Value::Signed(black_box(-3))),
                )
                .expect("in domain");
            black_box(&image);
        });
    });
    group.bench_function("raw-exposure", |b| {
        b.iter(|| {
            let index = black_box(7_usize);
            raw[index * 4 + 2..index * 4 + 4].copy_from_slice(&black_box(46_u16).to_le_bytes());
            black_box(&raw);
        });
    });
    group.finish();
}

fn status_write(c: &mut Bench) {
    let layout = Layout::compile_shared(status()).expect("valid");
    let status = layout.field(1).expect("declared");
    let mut image = StateImage::new(SharedLayout::clone(&layout), INSTANCE).expect("allocated");
    let mut raw = [0_u8; 256];
    let mut group = c.benchmark_group("layout-status-write");
    group.bench_function("checked-two-bit", |b| {
        b.iter(|| {
            image
                .write(status, black_box(257), Some(Value::Enum(black_box(1))))
                .expect("admitted");
            black_box(&image);
        });
    });
    group.bench_function("raw-two-bit", |b| {
        b.iter(|| {
            let entry = black_box(257_usize);
            let shift = (entry % 4) * 2;
            let byte = &mut raw[entry / 4];
            *byte = (*byte & !(0b11 << shift)) | (black_box(1_u8) << shift);
            black_box(&raw);
        });
    });
    group.finish();
}

fn open(c: &mut Bench) {
    let layout = Layout::compile_shared(status()).expect("valid");
    let bytes = [0_u8; 256];
    let epoch = Epoch {
        instance: INSTANCE,
        sequence: 0,
    };
    let mut group = c.benchmark_group("layout-open");
    group.bench_function("status-256", |b| {
        b.iter(|| {
            black_box(
                StateImage::open(
                    SharedLayout::clone(&layout),
                    epoch,
                    black_box(bytes.as_slice()),
                )
                .expect("canonical"),
            )
        });
    });
    group.finish();
}

bench_group!(benches, compile, exposure_write, status_write, open);
bench_main!(benches);
