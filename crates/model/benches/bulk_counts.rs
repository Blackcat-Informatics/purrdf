// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Instruction and allocation counts for a contiguous fixed image column.
#![allow(missing_docs)]

use purrdf_alloc_probe::CountingAllocator;
use purrdf_model::layout::{
    FieldSpec, InstanceId, KindSpec, Layout, LayoutSpec, PhysicalSpec, PlacementSpec, SchemaSpec,
    StateImage,
};
use purrdf_testkit::bench::counter::{CountRows, run_prepared_count_rows};
use std::sync::Arc;

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

fn main() {
    let spec = CountRows {
        bench: "model_bulk",
        rows: &["load", "store", "signed_store"],
        size: ("PURRDF_MODEL_ROWS", 4096),
        samples: "PURRDF_MODEL_SAMPLES",
    };
    run_prepared_count_rows(
        &spec,
        &|row, size, window| {
            let count = size as u64;
            let layout = Arc::new(
                Layout::compile(LayoutSpec {
                    schema: SchemaSpec {
                        fields: vec![FieldSpec::new(
                            1,
                            "reading".to_owned(),
                            if row == "signed_store" {
                                KindSpec::Signed { bits: 16 }
                            } else {
                                KindSpec::Unsigned { bits: 16 }
                            },
                            Some(count),
                        )],
                        records: vec![],
                        dictionaries: vec![],
                        tables: vec![],
                    },
                    physical: PhysicalSpec {
                        size: count * 2,
                        placements: vec![PlacementSpec {
                            field: 1,
                            bit_offset: 0,
                            stride_bits: 0,
                            big_endian: false,
                        }],
                        reserved: vec![],
                    },
                })
                .unwrap(),
            );
            let field = layout.field(1).unwrap();
            let mut image = StateImage::new(layout, InstanceId([0; 16])).unwrap();
            if row == "signed_store" {
                let values: Vec<_> = (0..count)
                    .map(|n| i64::try_from(n % 65536).unwrap() - 32768)
                    .collect();
                let result = window(Box::new(|| {
                    image.write_signed(field, 0, &values).unwrap();
                    std::hint::black_box(image.as_bytes());
                    count
                }));
                let mut output = vec![0; size];
                image.read_signed(field, 0, &mut output).unwrap();
                assert_eq!(output, values);
                return result;
            }
            let values: Vec<_> = (0..count).map(|n| n & 65535).collect();
            let mut output = vec![0; size];
            let measured = match row {
                "load" => {
                    image.write_unsigned(field, 0, &values).unwrap();
                    window(Box::new(|| {
                        image.read_unsigned(field, 0, &mut output).unwrap();
                        std::hint::black_box(&output);
                        count
                    }))
                }
                "store" => {
                    let result = window(Box::new(|| {
                        image.write_unsigned(field, 0, &values).unwrap();
                        std::hint::black_box(image.as_bytes());
                        count
                    }));
                    image.read_unsigned(field, 0, &mut output).unwrap();
                    result
                }
                _ => unreachable!("registered operation"),
            };
            assert_eq!(output, values);
            measured
        },
        &|work| purrdf_alloc_probe::whole_process_report(work),
    );
}
