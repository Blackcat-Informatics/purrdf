// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use purrdf_core::{
    RdfDataset, RdfLiteral,
    ir::{BlankScope, RdfDatasetBuilder},
};
use purrdf_events::TextDirection;

pub(super) fn source(
    rows: usize,
) -> Result<std::sync::Arc<RdfDataset>, Box<dyn std::error::Error>> {
    let mut b = RdfDatasetBuilder::new();
    let p = b.intern_iri("https://example.org/p")?;
    let mut o = b.intern_iri("https://example.org/object")?;
    if rows > 1 {
        let empty = b.intern_iri("https://example.org/empty")?;
        b.declare_named_graph(empty)?;
        let left = b.intern_blank("person", BlankScope(2))?;
        let right = b.intern_blank("person", BlankScope(1))?;
        let text = b.intern_literal(RdfLiteral {
            lexical_form: "قط".into(),
            datatype: None,
            language: Some("ar".into()),
            direction: Some(TextDirection::Rtl),
        })?;
        let inner = b.intern_triple(left, p, text)?;
        o = b.intern_triple(right, p, inner)?;
        let g = b.intern_iri("https://example.org/reifiers")?;
        let annotation_graph = b.intern_blank("annotations", BlankScope(1))?;
        let r = b.intern_iri("https://example.org/r")?;
        b.push_reifier_in_graph(r, o, Some(g))?;
        b.push_annotation_in_graph(r, p, text, Some(annotation_graph))?;
    }
    for i in 0..rows {
        // The reifier predicate also occurs as an ordinary subject.
        let s = if i == 0 && rows > 1 {
            b.intern_iri(purrdf_core::vocab::rdf::REIFIES)?
        } else {
            b.intern_iri(&format!("https://example.org/subject/{i}"))?
        };
        b.push_quad(s, p, o, None)?;
    }
    Ok(b.freeze()?)
}
