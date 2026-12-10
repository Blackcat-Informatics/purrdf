// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The shared archive-scope fixture: a frozen dataset of 128 records, each its own
//! named graph, and the one import path the bench and the byte-identity test share.

use std::sync::Arc;

use purrdf_core::ir::import::DatasetImporter;
use purrdf_rdf::{RdfDataset, RdfDatasetBuilder, RdfLiteral};

/// Records in one archive segment.
pub(super) const RECORDS: usize = 128;

/// A scope of `records` records of `per_record` quads: each record is a named
/// graph of subjects over a small shared predicate set, mixing record-local IRIs,
/// language-tagged text, typed integers and a record-scoped blank node.
pub(super) fn scope(records: usize, per_record: usize) -> Arc<RdfDataset> {
    let mut builder = RdfDatasetBuilder::new();
    let predicates: Vec<_> = (0..8)
        .map(|k| {
            builder
                .intern_iri(&format!("http://example.org/p/{k}"))
                .expect("predicate interns")
        })
        .collect();
    for record in 0..records {
        let graph = builder
            .intern_iri(&format!("http://example.org/record/{record}"))
            .expect("graph interns");
        for row in 0..per_record {
            let subject = builder
                .intern_iri(&format!("http://example.org/record/{record}/s{}", row / 4))
                .expect("subject interns");
            let object = match row % 3 {
                0 => builder.intern_literal(RdfLiteral::language_tagged(
                    format!("value {record} {row} lorem ipsum dolor sit amet"),
                    "en",
                )),
                1 => builder.intern_literal(RdfLiteral::typed(
                    (record * per_record + row).to_string(),
                    "http://www.w3.org/2001/XMLSchema#integer",
                )),
                _ => builder.intern_iri(&format!("http://example.org/object/{}", row % 97)),
            }
            .expect("object interns");
            builder
                .push_quad(subject, predicates[row % 8], object, Some(graph))
                .expect("quad stores");
        }
    }
    builder.freeze().expect("scope freezes")
}

/// Import `source` into a fresh builder and freeze it: the path a consumer takes
/// from a read scope to a dataset it can write.
pub(super) fn import(source: &RdfDataset) -> Arc<RdfDataset> {
    let mut builder = RdfDatasetBuilder::new();
    DatasetImporter::new(&mut builder, source)
        .expect("importer binds")
        .append()
        .expect("scope imports");
    builder.freeze().expect("import freezes")
}
