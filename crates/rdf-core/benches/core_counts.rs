// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Allocation and instruction counts for term walks, views, edits, packs and TSV output.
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

// The first subject probe pulls one sealed page. Repeating it reuses that page.
fn paged(n: usize, warm: bool, window: &CountWindow<'_>) -> (u64, String) {
    use purrdf_core::{
        CountingDemandProvider, DatasetView, GraphMatch, PagedDataset, term_fixture::iri,
    };
    let triples: Vec<_> = (0..n)
        .map(|i| (iri(&format!("s{i}")), iri("p"), iri("o")))
        .collect();
    let pages = purrdf_core::term_fixture::split_pages(&triples, n.min(16)).unwrap();
    let provider = std::sync::Arc::new(CountingDemandProvider::new(
        pages
            .into_iter()
            .map(|page| Box::new(move || page.clone()) as Box<dyn Fn() -> _ + Send + Sync>)
            .collect(),
    ));
    let dataset = PagedDataset::from_provider(provider.clone()).unwrap();
    let subject = dataset
        .term_id_by_value(&triples[n / 2].0)
        .unwrap()
        .unwrap();
    let probe = || {
        dataset
            .quads_for_pattern(Some(subject), None, None, GraphMatch::Any)
            .count()
    };
    if warm {
        assert_eq!(probe(), 1);
    }
    let before = provider.hits();
    let measured = window(Box::new(|| probe() as u64));
    assert_eq!(measured.0, 1);
    assert_eq!(provider.hits() - before, usize::from(!warm));
    measured
}

fn run(row: &str, n: usize, window: &CountWindow<'_>) -> (u64, String) {
    assert!(n > 0);
    if matches!(row, "fold" | "consume" | "copy_term") {
        let term = purrdf_core::term_fixture::triple_chain(n);
        if row == "copy_term" {
            let mut copy = None;
            let result = window(Box::new(|| {
                copy = Some(std::hint::black_box(term.clone()));
                n as u64
            }));
            assert_eq!(copy.as_ref(), Some(&term));
            return result;
        }
        if row == "fold" {
            return window(Box::new(|| {
                let leaves = term.fold(|_| 1_u64, |s, p, o| s + p + o);
                assert_eq!(leaves, n as u64 * 2 + 1);
                leaves
            }));
        }
        return window(Box::new(|| {
            let leaves = term
                .try_fold_owned(
                    |_| Ok::<_, std::convert::Infallible>(1_u64),
                    |s, p, o| Ok(s + p + o),
                )
                .unwrap();
            assert_eq!(leaves, n as u64 * 2 + 1);
            leaves
        }));
    }
    if row == "page_cold" || row == "page_warm" {
        return paged(n, row == "page_warm", window);
    }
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
                "page_cold",
                "page_warm",
                "fold",
                "consume",
                "copy_term",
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
