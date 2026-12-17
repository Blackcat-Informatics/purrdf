// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use purrdf_rdf::{RdfDataset, RdfDatasetBuilder, RdfLiteral};
use purrdf_shapes::engine::{PreparedShapes, parse_shapes};
use std::sync::Arc;

pub(super) const SELECTED_GRAPH: &str = "https://example.org/selected";

pub(super) fn named_graph_data(rows: usize) -> Arc<RdfDataset> {
    let mut builder = RdfDatasetBuilder::new();
    let predicate = builder.intern_iri("https://example.org/value").unwrap();
    let rdf_type = builder.intern_iri(purrdf_iri::vocab::rdf::TYPE).unwrap();
    let subclass = builder
        .intern_iri(purrdf_iri::vocab::rdfs::SUB_CLASS_OF)
        .unwrap();
    let child = builder.intern_iri("https://example.org/Child").unwrap();
    let parent = builder.intern_iri("https://example.org/Parent").unwrap();
    let selected = builder.intern_iri(SELECTED_GRAPH).unwrap();
    let sibling = builder.intern_iri("https://example.org/sibling").unwrap();
    let good = builder.intern_literal(RdfLiteral::simple("good")).unwrap();
    let bad = builder.intern_literal(RdfLiteral::simple("bad")).unwrap();
    builder
        .push_quad(child, subclass, parent, Some(selected))
        .unwrap();
    for row in 0..rows {
        let subject = builder
            .intern_iri(&format!("https://example.org/subject{row}"))
            .unwrap();
        builder
            .push_quad(subject, rdf_type, child, Some(selected))
            .unwrap();
        builder
            .push_quad(subject, predicate, good, Some(selected))
            .unwrap();
        builder
            .push_quad(subject, predicate, bad, Some(sibling))
            .unwrap();
        builder
            .push_annotation_in_graph(subject, predicate, bad, Some(sibling))
            .unwrap();
        builder.push_quad(subject, predicate, bad, None).unwrap();
    }
    builder.freeze().expect("named-graph data")
}

pub(super) fn preparation() -> PreparedShapes {
    let shapes = Arc::new(parse_shapes(
        "@prefix sh: <http://www.w3.org/ns/shacl#> . <https://example.org/Shape> a sh:NodeShape; sh:targetClass <https://example.org/Parent>; sh:property [ sh:path <https://example.org/value>; sh:minCount 1; sh:maxCount 1 ] .",
        None,
    ).expect("named-graph shapes"));
    PreparedShapes::new(shapes)
}
