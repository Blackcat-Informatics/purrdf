// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Allocation and instruction counts for RDF edits, pack construction and TSV output.
//! Inputs precede the window and outputs stay live through its end.

use purrdf_core::{
    CANON_CORPUS_POLICY, CanonicalizationControl, DatasetMut, MutableDataset, PackBuilder,
    QuadValues, RdfDatasetBuilder, RecordKind, RecordValues, SssomMapping, SssomMappingSet,
    SssomMeta, TermValue, ir::pack::dict::PackDict, sssom::serialize_tsv,
};
use purrdf_testkit::bench::counter::{CountRows, CountWindow, run_prepared_count_rows};

#[path = "../tests/support/nested_chain.rs"]
mod nested_chain;

#[global_allocator]
static GLOBAL: purrdf_alloc_probe::CountingAllocator = purrdf_alloc_probe::CountingAllocator;

fn measure<T>(
    window: &CountWindow<'_>,
    operation: impl FnOnce() -> T,
    check: impl FnOnce(&T) -> u64,
) -> (u64, String) {
    let mut output = None;
    let result = window(Box::new(|| {
        let value = std::hint::black_box(operation());
        let witness = check(&value);
        output = Some(value);
        witness
    }));
    drop(output);
    result
}

fn records(n: usize) -> Vec<RecordValues> {
    (0..n)
        .map(|i| RecordValues {
            kind: RecordKind::Ordinary,
            quad: QuadValues::quad(
                TermValue::iri(format!("https://example.org/entity/{i}")),
                TermValue::iri("https://example.org/label"),
                TermValue::lang_literal(format!("value {i}"), "en"),
                TermValue::iri("https://example.org/data"),
            ),
        })
        .collect()
}

// The second root sorts before the chain, preventing a discovery-order shortcut.
fn mixed_chain(n: usize) -> std::sync::Arc<purrdf_core::RdfDataset> {
    let mut builder = RdfDatasetBuilder::new();
    let a = builder.intern_iri("https://example.org/a").unwrap();
    let b = builder.intern_iri("https://example.org/b").unwrap();
    let mut term = b;
    for _ in 0..n {
        term = builder.intern_triple(b, b, term).unwrap();
    }
    builder.push_quad(a, b, term, None).unwrap();
    let other = builder.intern_triple(a, b, a).unwrap();
    builder.push_quad(b, b, other, None).unwrap();
    builder.freeze().unwrap()
}

fn run(row: &str, n: usize, window: &CountWindow<'_>) -> (u64, String) {
    assert!(n > 0);
    if row == "sssom" {
        let set = SssomMappingSet::new(
            SssomMeta::default(),
            (0..n)
                .map(|i| SssomMapping {
                    subject_id: format!("ex:s{i}"),
                    predicate_id: "skos:exactMatch".to_owned(),
                    object_id: format!("ex:o{i}"),
                    mapping_justification: "semapv:ManualMappingCuration".to_owned(),
                    confidence: i.is_multiple_of(3).then_some(0.75),
                    ..Default::default()
                })
                .collect(),
        );
        return measure(window, || serialize_tsv(&set), |tsv| tsv.len() as u64);
    }
    if row == "mixed_dict" {
        let dataset = mixed_chain(n);
        return measure(
            window,
            || PackDict::encode(dataset.as_ref()),
            |dict| {
                assert_eq!(dict.n_terms(), n as u64 + 3);
                dict.n_terms()
            },
        );
    }
    if row == "nested_dict" {
        let chain = nested_chain::chain(n);
        return measure(
            window,
            || PackDict::encode(chain.as_ref()),
            |dict| {
                assert_eq!(dict.n_terms(), n as u64 + 1);
                dict.n_terms()
            },
        );
    }
    let mut rows = records(n);
    let mut builder = RdfDatasetBuilder::new();
    if row == "pack" || row == "lookup" {
        for row in &rows {
            builder.push_record(row).unwrap();
        }
        let dataset = builder.freeze().unwrap();
        if row == "lookup" {
            let dict = PackDict::encode(dataset.as_ref()).decode().unwrap();
            return window(Box::new(|| {
                rows.iter()
                    .map(|row| dict.id_by_value(&row.quad.o).unwrap())
                    .sum()
            }));
        }
        return measure(
            window,
            || {
                PackBuilder::build_bytes(
                    &dataset,
                    &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None),
                )
                .unwrap()
            },
            |bytes| bytes.len() as u64,
        );
    }
    if row == "patch" {
        for row in &mut rows {
            row.quad.g = None;
        }
    }
    let mut delta = MutableDataset::new(builder.freeze().unwrap());
    if row == "patch" {
        return window(Box::new(|| {
            delta.apply_record_patch(None, &[], &rows, &[]).unwrap();
            assert_eq!(delta.effective_count(), n);
            delta.effective_count() as u64
        }));
    }
    let mut rows = rows.into_iter();
    let mut insert = |delta: &mut MutableDataset| {
        for row in rows.by_ref() {
            assert!(delta.insert(row.quad).unwrap());
        }
    };
    if row == "snapshot" {
        insert(&mut delta);
        return measure(
            window,
            || delta.snapshot_view().unwrap(),
            |view| view.delta().quad_count() as u64,
        );
    }
    if row == "insert" {
        return window(Box::new(|| {
            insert(&mut delta);
            assert_eq!(delta.effective_count(), n);
            delta.effective_count() as u64
        }));
    }
    unreachable!()
}

fn main() {
    run_prepared_count_rows(
        &CountRows {
            bench: "core_counts",
            rows: &[
                "insert",
                "patch",
                "snapshot",
                "pack",
                "lookup",
                "nested_dict",
                "mixed_dict",
                "sssom",
            ],
            size: ("PURRDF_CORE_ROWS", 256),
            samples: "PURRDF_CORE_SAMPLES",
        },
        &run,
        &|work| purrdf_alloc_probe::whole_process_report(work),
    );
}
