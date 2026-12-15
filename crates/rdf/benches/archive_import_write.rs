// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

// Bench entry points and probe helpers are private measurement tooling, not API.
#![allow(missing_docs)]

//! Report-only wall time of the archive-shaped path: replay a stored view with
//! `DatasetImporter::try_append`, `freeze`, then the generation-one GTS writer.
//!
//! `cargo bench -p purrdf-rdf --bench archive_import_write`. The fixture is 128
//! records of about 16 KB of markdown-shaped RDF: sixty headings, paragraphs and
//! links per record, each with its own element IRI, text and offsets. The source
//! view is built before any clock starts. Each phase is a separate group timed
//! by the testkit harness; the input of a phase is built untimed by its setup.

use std::hint::black_box;

use purrdf_core::ir::import::DatasetImporter;
use purrdf_core::{RdfDataset, RdfDatasetBuilder, RdfLiteral, TermId};
use purrdf_hash::fnv::fnv1a64;
use purrdf_hash::mix::lcg64_next;
use purrdf_rdf::RdfLookaside;
use purrdf_rdf::gts_compose::SnapshotBuilder;
use purrdf_rdf::gts_write::{to_gts, to_writer};
use purrdf_testkit::bench::{BatchSize, Bench, bench_group, bench_main};

const RECORDS: usize = 128;
const ELEMENTS: usize = 60;

fn text(seed: usize, bytes: usize) -> String {
    let mut out = String::with_capacity(bytes);
    let mut state = seed as u64 + 1;
    while out.len() < bytes {
        let drawn = lcg64_next(&mut state, 1);
        out.push_str(
            ["alpha ", "beta ", "gamma ", "delta ", "epsilon ", "zeta "]
                [(drawn >> 60) as usize % 6],
        );
    }
    out
}

fn lit(builder: &mut RdfDatasetBuilder, lexical: String, datatype: &str) -> TermId {
    builder
        .intern_literal(RdfLiteral {
            lexical_form: lexical,
            datatype: Some(datatype.to_owned()),
            language: None,
            direction: None,
        })
        .expect("literal interns")
}

fn source() -> std::sync::Arc<RdfDataset> {
    const XSD: &str = "http://www.w3.org/2001/XMLSchema#";
    let mut b = RdfDatasetBuilder::new();
    let ty = b.intern_iri("http://example.org/type").unwrap();
    let kinds = [
        b.intern_iri("http://example.org/Heading").unwrap(),
        b.intern_iri("http://example.org/Paragraph").unwrap(),
        b.intern_iri("http://example.org/Link").unwrap(),
    ];
    let preds: Vec<TermId> = ["text", "level", "start", "end", "parent", "href", "label"]
        .iter()
        .map(|p| b.intern_iri(&format!("http://example.org/{p}")).unwrap())
        .collect();
    for r in 0..RECORDS {
        let graph = b
            .intern_iri(&format!("http://example.org/rec/{r}"))
            .unwrap();
        for e in 0..ELEMENTS {
            let kind = e % 3;
            let el = b
                .intern_iri(&format!("http://example.org/rec/{r}/el/{e}"))
                .unwrap();
            let parent = b
                .intern_iri(&format!("http://example.org/rec/{r}/el/{}", e / 3 * 3))
                .unwrap();
            let bytes = [40, 180, 30][kind];
            let t = lit(&mut b, text(r * 1000 + e, bytes), &format!("{XSD}string"));
            let start = lit(&mut b, (e * 270).to_string(), &format!("{XSD}integer"));
            let end = lit(
                &mut b,
                (e * 270 + bytes).to_string(),
                &format!("{XSD}integer"),
            );
            let level = lit(&mut b, (e % 4 + 1).to_string(), &format!("{XSD}integer"));
            let mut rows = vec![
                (ty, kinds[kind]),
                (preds[0], t),
                (preds[1], level),
                (preds[2], start),
                (preds[3], end),
                (preds[4], parent),
            ];
            if kind == 2 {
                let href = b
                    .intern_iri(&format!("http://example.org/rec/{r}/href/{e}"))
                    .unwrap();
                let label = lit(&mut b, text(e, 20), &format!("{XSD}string"));
                rows.push((preds[5], href));
                rows.push((preds[6], label));
            }
            // Inline spans and anchors: each its own node, reached from the element.
            for k in 0..8 {
                let span = b
                    .intern_iri(&format!("http://example.org/rec/{r}/el/{e}/span/{k}"))
                    .unwrap();
                rows.push((preds[(k % 3) + 2], span));
            }
            for (p, o) in rows {
                b.push_quad(el, p, o, Some(graph)).unwrap();
            }
        }
    }
    b.freeze().expect("source freezes")
}

/// Build the stored view and import it into a fresh builder, outside any timed
/// interval, so a phase can measure only its own work.
fn imported(src: &RdfDataset) -> RdfDatasetBuilder {
    let mut builder = RdfDatasetBuilder::new();
    let mut importer = DatasetImporter::new(&mut builder, src).unwrap();
    importer.append().unwrap();
    drop(importer);
    builder
}

fn frozen(src: &RdfDataset) -> std::sync::Arc<RdfDataset> {
    imported(src).freeze().unwrap()
}

fn phases(c: &mut Bench) {
    let src = source();
    let frozen_once = frozen(&src);
    let bytes = to_gts(&frozen_once, &RdfLookaside::default(), "purrdf").unwrap();
    println!(
        "source terms {} quads {} gts_bytes {} fnv64 {:016x}",
        src.term_count(),
        src.quads().count(),
        bytes.len(),
        fnv1a64(&bytes),
    );
    let mut group = c.benchmark_group("archive-import-write");
    group.bench_function("import", |b| {
        b.iter_batched(
            RdfDatasetBuilder::new,
            |mut builder| {
                let mut importer = DatasetImporter::new(&mut builder, &*src).unwrap();
                importer.append().unwrap();
                black_box(importer.stats());
                drop(importer);
                builder
            },
            BatchSize::LargeInput,
        );
    });
    group.bench_function("freeze", |b| {
        b.iter_batched(
            || imported(&src),
            |builder| black_box(builder.freeze().unwrap()),
            BatchSize::LargeInput,
        );
    });
    group.bench_function("add", |b| {
        b.iter_batched_ref(
            || frozen(&src),
            |frozen| {
                let mut snapshot = SnapshotBuilder::default();
                snapshot.add_dataset(frozen).unwrap();
                black_box(snapshot)
            },
            BatchSize::LargeInput,
        );
    });
    group.bench_function("to_writer", |b| {
        b.iter_batched_ref(
            || frozen(&src),
            |frozen| black_box(to_writer(frozen, &RdfLookaside::default(), "purrdf").unwrap()),
            BatchSize::LargeInput,
        );
    });
    group.bench_function("write", |b| {
        b.iter_batched_ref(
            || frozen(&src),
            |frozen| black_box(to_gts(frozen, &RdfLookaside::default(), "purrdf").unwrap()),
            BatchSize::LargeInput,
        );
    });
    group.finish();
}

bench_group!(benches, phases);
bench_main!(benches);
