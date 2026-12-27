// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Fixed-work resource validation and native union probes, excluding setup.
#![allow(missing_docs)]

#[path = "support/resource_graph.rs"]
mod fixture;

use fixture::{SELECTED_GRAPH, named_graph_data, preparation};
use purrdf_core::{DatasetView, GraphMatch, GraphSelector, TermValue};
use purrdf_shapes::{data_view::ShaclDatasetView, rust_model::validate_resource_graph};
use purrdf_testkit::bench::counter::{CountRows, CountWindow, run_prepared_count_rows};
use std::{hint::black_box, sync::Arc};
use thin_rust_alloc_probe::CountingAllocator;

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

fn measure(row: &str, size: usize, window: &CountWindow<'_>) -> (u64, String) {
    let source = named_graph_data(size);
    let selected = GraphSelector::Named(TermValue::iri(SELECTED_GRAPH));
    let prepared = preparation();
    let union = ShaclDatasetView::project(Arc::clone(&source));
    let run = || validate_resource_graph(&source, &selected, &prepared).unwrap();
    assert!(run().conforms);
    purrdf_par::broadcast(|_| ()).expect("worker initialization");
    match row {
        "validate" | "reuse" => {
            let mut result = None;
            let measured = window(Box::new(|| {
                let report = if row == "validate" {
                    let cold =
                        purrdf_shapes::engine::PreparedShapes::new(Arc::clone(prepared.shapes()));
                    validate_resource_graph(&source, &selected, &cold).unwrap()
                } else {
                    run()
                };
                let report = result.insert(black_box(report));
                u64::from(report.conforms)
            }));
            assert!(result.unwrap().conforms);
            measured
        }
        "bind" | "evaluate" => {
            let view = Arc::new(ShaclDatasetView::named_graph(
                Arc::clone(&source),
                source.term_id_by_iri(SELECTED_GRAPH).unwrap(),
            ));
            let bind = || prepared.bind_view(Arc::clone(&view)).unwrap();
            let bound = bind();
            assert!(bound.validate().unwrap().conforms);
            let mut validator = None;
            let mut report = None;
            let measured = window(Box::new(|| {
                if row == "bind" {
                    validator = Some(black_box(bind()));
                    1
                } else {
                    u64::from(report.insert(bound.validate().unwrap()).conforms)
                }
            }));
            if let Some(bound) = validator {
                assert!(bound.validate().unwrap().conforms);
            }
            assert_eq!(measured.0, 1);
            measured
        }
        "union_scan" => {
            let measured = window(Box::new(|| union.quads().count() as u64));
            assert_eq!(measured.0, size as u64 * 3 + 1);
            measured
        }
        "union_estimate" => {
            let measured = window(Box::new(|| {
                union.cardinality_estimate(None, None, None, GraphMatch::Any)
            }));
            assert!(measured.0 > size as u64 * 3);
            measured
        }
        _ => unreachable!("registered rows only"),
    }
}

fn main() {
    let spec = CountRows {
        bench: "resource_counts",
        rows: &[
            "validate",
            "reuse",
            "bind",
            "evaluate",
            "union_scan",
            "union_estimate",
        ],
        size: ("PURRDF_RESOURCE_ROWS", 10_000),
        samples: "PURRDF_RESOURCE_SAMPLES",
    };
    run_prepared_count_rows(&spec, &measure, &|work| {
        thin_rust_alloc_probe::whole_process_report(work)
    });
}
