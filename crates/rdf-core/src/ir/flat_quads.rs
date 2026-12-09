// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The flat value-quad stream of any dataset view.

use crate::{DatasetView, QuadIds, QuadValues, TermLookupError};

/// Flatten any [`DatasetView`] into the source-faithful flat value-quad stream
/// with every quad collapsed to the default graph (`g == None`): the base quads
/// (graph names dropped), then the RDF 1.2 statement layer re-materialized as
/// `<reifier> rdf:reifies <<( s p o )>>` rows and the annotation rows.
///
/// [`RdfDataset::flat_default_graph_quads`](crate::RdfDataset::flat_default_graph_quads)
/// delegates here, so a composite, delta or paged view yields exactly the quads a
/// dataset of the same contents yields, without freezing the view first. The order
/// is the view's own: base quads, then reifier rows, then annotation rows.
///
/// Each item is a value or the typed failure that stopped the term's resolution
/// ([`TermLookupError::Read`] for the view's read failure, [`TermLookupError::ForeignId`]
/// for an id of another view). After the last row the stream reports the view's
/// latched read failure, if any, as one further `Err`, so a view whose iterators
/// stopped early on a failed read never looks complete.
pub fn flat_default_graph_quads_view<V: DatasetView>(
    view: &V,
) -> impl Iterator<Item = Result<QuadValues, TermLookupError<V::ReadError>>> + '_ {
    let flat = move |q: QuadIds<V::Id>| {
        Ok(QuadValues {
            s: view.term_value(q.s)?,
            p: view.term_value(q.p)?,
            o: view.term_value(q.o)?,
            g: None,
        })
    };
    view.quads()
        .map(flat)
        .chain(view.reifier_quads().map(flat))
        .chain(view.annotation_quads().map(flat))
        .chain(
            std::iter::once_with(move || view.read_error().map(|e| Err(TermLookupError::Read(e))))
                .flatten(),
        )
}
