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
static GLOBAL: thin_rust_alloc_probe::CountingAllocator = thin_rust_alloc_probe::CountingAllocator;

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

fn utilities(row: &str, n: usize, window: &CountWindow<'_>) -> (u64, String) {
    use purrdf_core::fno::{FnFunction, FnOutput, FnoCatalog, FnoCatalogInput, to_ntriples};
    use purrdf_core::imports::ImportMap;
    use purrdf_core::provenance::{DatasetProvenance, OriginKind};

    let iri = |i: usize| format!("https://example.org/doc/{i}");
    match row {
        "provenance" | "provenance_repeat" => {
            let inputs: Vec<_> = (0..n)
                .map(|i| {
                    let key = if row == "provenance" { i } else { i % 4 };
                    (iri(key), format!("artifact/{key}"))
                })
                .collect();
            measure(
                window,
                || {
                    let mut data = DatasetProvenance::new();
                    for (name, path) in inputs {
                        let unit = data.register_unit(name, OriginKind::Source).unwrap();
                        let artifact = data.register_artifact(path).unwrap();
                        data.intern_origin_set(vec![(unit, artifact)]).unwrap();
                    }
                    data
                },
                |data| {
                    let expected = if row == "provenance" { n } else { n.min(4) };
                    assert_eq!(data.units.len(), expected);
                    assert_eq!(data.artifacts.len(), expected);
                    assert_eq!(data.origin_sets.len(), expected);
                    expected as u64
                },
            )
        }
        "imports" => {
            let empty = RdfDatasetBuilder::new().freeze().unwrap();
            let mut map = ImportMap::default();
            let links: Vec<_> = (0..n).map(iri).collect();
            for link in &links {
                map.try_insert(link, empty.clone()).unwrap();
            }
            let repeated: Vec<_> = links.iter().chain(&links).cloned().collect();
            measure(
                window,
                || map.closure_with_links(&empty, &repeated),
                |result| {
                    assert_eq!(result.unresolved(), &[] as &[String]);
                    assert_eq!(result.documents().len(), n);
                    n as u64
                },
            )
        }
        "diagnostics" => {
            let locations: Vec<_> = (0..n)
                .map(|i| {
                    purrdf_core::RdfLocation::logical(iri(i))
                        .with_line(i as u64 + 1)
                        .with_column(3)
                })
                .collect();
            window(Box::new(|| {
                locations
                    .iter()
                    .map(|location| location.display().len() as u64)
                    .sum()
            }))
        }
        "fno" => {
            let catalog = FnoCatalog::try_new(FnoCatalogInput {
                ontology_iri: "https://example.org/vocab".to_owned(),
                document_iri: "https://example.org/vocab/projections/functions".to_owned(),
                doc_label: TermValue::lang_literal("Functions", "en"),
                banner: TermValue::lang_literal("Catalogue", "fr"),
                functions: (0..n)
                    .map(|i| FnFunction {
                        iri: iri(i),
                        label: TermValue::lang_literal(format!("function {i}"), "en"),
                        description: None,
                        kind_types: Vec::new(),
                        see_also: None,
                        expects: Vec::new(),
                        output: FnOutput {
                            iri: format!("https://example.org/output/{i}"),
                            predicate: None,
                            r#type: "https://example.org/type".to_owned(),
                            label: None,
                            description: None,
                        },
                    })
                    .collect(),
                params: Vec::new(),
                implementations: Vec::new(),
                mappings: Vec::new(),
            })
            .unwrap();
            measure(window, || to_ntriples(&catalog), |text| text.len() as u64)
        }
        _ => unreachable!(),
    }
}

fn frozen_cost(row: &str, builder: RdfDatasetBuilder, window: &CountWindow<'_>) -> (u64, String) {
    use purrdf_core::{
        CompositeDatasetView, DatasetView, GraphMatch, SnapshotStatistics, StatisticsStream,
        ViewLimits,
    };

    if row == "freeze" {
        return measure(
            window,
            || builder.freeze().unwrap(),
            |frozen| frozen.quad_count() as u64,
        );
    }
    let data = builder.freeze().unwrap();
    let rows = data.quad_count() as u64;
    if row == "compose" {
        let parts = vec![data.clone(), data];
        let mut output = None;
        let result = window(Box::new(|| {
            output = Some(
                CompositeDatasetView::with_shared_scopes(parts, ViewLimits::default()).unwrap(),
            );
            rows
        }));
        assert_eq!(output.unwrap().quads().count() as u64, rows);
        return result;
    }
    if row == "index_warm" || row == "stats_warm" {
        data.warm_query_indexes().unwrap();
    }
    let predicate = data.term_id_by_iri("https://example.org/label").unwrap();
    let result = window(Box::new(|| {
        if row == "index_cold" || row == "index_warm" {
            data.warm_query_indexes().unwrap();
            return rows;
        }
        SnapshotStatistics::predicate(
            data.as_ref(),
            predicate,
            GraphMatch::Any,
            StatisticsStream::Asserted,
        )
        .unwrap()
        .rows
        .value
    }));
    assert_eq!(result.0, rows);
    result
}

fn run(row: &str, n: usize, window: &CountWindow<'_>) -> (u64, String) {
    assert!(n > 0);
    if matches!(
        row,
        "provenance" | "provenance_repeat" | "imports" | "fno" | "diagnostics"
    ) {
        return utilities(row, n, window);
    }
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
    if matches!(
        row,
        "pack"
            | "lookup"
            | "freeze"
            | "compose"
            | "index_cold"
            | "index_warm"
            | "stats_cold"
            | "stats_warm"
    ) {
        for row in &rows {
            builder.push_record(row).unwrap();
        }
        if row != "pack" && row != "lookup" {
            return frozen_cost(row, builder, window);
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
                "freeze",
                "compose",
                "index_cold",
                "index_warm",
                "stats_cold",
                "stats_warm",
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
                "provenance",
                "provenance_repeat",
                "imports",
                "diagnostics",
                "fno",
            ],
            size: ("PURRDF_CORE_ROWS", 256),
            samples: "PURRDF_CORE_SAMPLES",
        },
        &run,
        &|work| thin_rust_alloc_probe::whole_process_report(work),
    );
}
