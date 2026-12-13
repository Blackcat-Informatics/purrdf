// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Canonical relabeling that consumes its input.
//!
//! The same label search and the same rewrite as [`canonical_relabel`](super::canonical_relabel),
//! over a dataset given by value: the search state is released before the
//! rewrite starts, and the statement rows are released segment by segment as
//! the rewritten rows are emitted.

use std::convert::Infallible;

use purrdf_lex::allocation::{Memory, Resident};

use super::control::{SearchRequest, SearchRun};
use super::{
    CanonError, CanonHash, CanonOutput, CanonPresentation, CanonScope, CanonState,
    CanonicalizationControl, finish_rebuild, relabeler_for,
};
use crate::NoopReservation;
use crate::ir::dataset::{QuadHandle, QuadIds, RdfDataset};
use crate::ir::skolem::{RowSource, rebuild_rows};
use crate::ir::term::TermId;

/// Relabel every blank node of `ds` to its canonical `c14n{n}` label, exactly
/// as [`canonical_relabel`](super::canonical_relabel) does, taking the input by
/// value.
///
/// The input is consumed and released as rows are emitted: the label search
/// finishes and frees its state first, then each segment of the input's
/// statement rows is freed as soon as its rewritten rows are in the output.
/// Peak memory therefore falls toward the larger of the input and the output
/// rather than their sum. The term dictionary of the input stays resident until
/// the rewrite ends, because the rewrite resolves terms through it.
///
/// The output is byte-for-byte what [`canonical_relabel`](super::canonical_relabel)
/// returns for the same dataset, including its source locations, content
/// addressing and every RDF 1.2 record surface. The input is dropped on every
/// outcome, including a refusal; a caller that needs it after a refusal keeps a
/// copy or calls [`canonical_relabel`](super::canonical_relabel).
///
/// # Errors
/// The refusals of [`canonical_relabel`](super::canonical_relabel), unchanged.
pub fn canonical_relabel_consuming(
    ds: RdfDataset,
    control: &mut CanonicalizationControl<'_>,
) -> Result<RdfDataset, CanonError> {
    control.run_with_workspace(
        || Ok(NoopReservation::<Infallible>::default()),
        SearchRequest::rdfc(
            CanonHash::Sha256,
            CanonPresentation::Overlay,
            None,
            CanonOutput::RelabeledDataset,
        ),
        CanonError::Storage,
        CanonError::Read,
        move |run| relabel_consuming(ds, run),
    )
}

/// The issued labels, owned apart from the search state that issued them.
struct OwnedLabels {
    /// Every label, concatenated in issue order.
    text: String,
    /// The end of each label in `text`, by issue ordinal.
    ends: Box<[usize]>,
    /// The ordinal at which each blank was labelled, by dictionary index; [`Self::NONE`] for
    /// a term that was issued no label.
    ordinals: Box<[u32]>,
}

impl OwnedLabels {
    const NONE: u32 = u32::MAX;

    /// Copy the labels `state` issued, in issue order.
    fn collect(state: &CanonState<'_, RdfDataset>) -> Result<Self, CanonError> {
        let order = state.canonical.order();
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        let mut bytes = 0_usize;
        for &id in order {
            let label = state
                .canonical
                .issued_for(id)
                .ok_or(CanonError::SourceInconsistent)?;
            bytes = bytes
                .checked_add(label.len())
                .ok_or(purrdf_lex::allocation::StorageError::SizeOverflow)?;
        }
        let mut text = String::new();
        memory.reserve_string(&mut text, bytes)?;
        let mut ends = Vec::new();
        memory.reserve(&mut ends, order.len())?;
        let terms = state.ds.term_count();
        let mut ordinals = Vec::new();
        memory.reserve(&mut ordinals, terms)?;
        ordinals.resize(terms, Self::NONE);
        for (ordinal, &id) in order.iter().enumerate() {
            let label = state
                .canonical
                .issued_for(id)
                .ok_or(CanonError::SourceInconsistent)?;
            text.push_str(label);
            ends.push(text.len());
            // Issue ordinals are below the term count, which a four-byte id bounds.
            ordinals[id.index()] =
                u32::try_from(ordinal).map_err(|_| CanonError::SourceInconsistent)?;
        }
        Ok(Self {
            text,
            ends: memory.boxed_slice(ends)?,
            ordinals: memory.boxed_slice(ordinals)?,
        })
    }

    fn count(&self) -> usize {
        self.ends.len()
    }

    fn label(&self, id: TermId) -> Option<&str> {
        let ordinal = *self.ordinals.get(id.index())?;
        if ordinal == Self::NONE {
            return None;
        }
        let ordinal = ordinal as usize;
        let start = ordinal.checked_sub(1).map_or(0, |before| self.ends[before]);
        Some(&self.text[start..self.ends[ordinal]])
    }
}

fn relabel_consuming(mut ds: RdfDataset, run: &SearchRun<'_>) -> Result<RdfDataset, CanonError> {
    let labels = CanonState::new(
        &ds,
        CanonScope::Dataset,
        CanonPresentation::Overlay,
        CanonHash::Sha256,
        run,
    )
    .with_issued_labels(|state, _| OwnedLabels::collect(state))?;
    // The search state is gone; only the owned labels and the input remain.
    let mut relabeler = relabeler_for(&ds, labels.count(), |id| labels.label(id), |_, _| {}, run)?;
    let rows = ds.take_rows();
    let builder = ds.rebuild_builder();
    let result = rebuild_rows(
        &ds,
        builder,
        RowSource {
            quads: rows.quads.enumerate().map(|(index, row)| {
                let handle = QuadHandle::from_index(index as u32);
                (QuadIds::from(row), ds.location_of(handle).cloned())
            }),
            reifiers: rows.reifiers,
            annotations: rows.annotations,
            graphs: rows.named_graphs,
        },
        &mut relabeler,
    );
    finish_rebuild(result, run)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::builder::RdfDatasetBuilder;
    use crate::ir::term::BlankScope;
    use crate::{CANON_CORPUS_POLICY, RdfLiteral, RdfLocation};
    use purrdf_testkit::prop::prelude::*;

    /// One generated statement surface over a pool of IRIs, blank nodes of two
    /// scopes and plain literals.
    /// A triple term over three pool indices.
    type Triple = (u8, u8, u8);

    #[derive(Clone, Debug)]
    struct Spec {
        quads: Vec<(u8, u8, u8, Option<u8>)>,
        reifiers: Vec<(u8, Triple, Option<u8>)>,
        annotations: Vec<(u8, u8, u8, Option<u8>)>,
        declared: Vec<u8>,
        located: Vec<usize>,
    }

    fn spec() -> impl Strategy<Value = Spec> {
        let node = 0u8..10;
        let graph = prop::option::of(0u8..10);
        (
            prop::collection::vec((node.clone(), 0u8..2, node.clone(), graph.clone()), 0..24),
            prop::collection::vec(
                (
                    node.clone(),
                    (node.clone(), 0u8..2, node.clone()),
                    graph.clone(),
                ),
                0..6,
            ),
            prop::collection::vec((node.clone(), 0u8..2, node.clone(), graph), 0..6),
            prop::collection::vec(node, 0..4),
            prop::collection::vec(0usize..24, 0..6),
        )
            .prop_map(|(quads, reifiers, annotations, declared, located)| Spec {
                quads,
                reifiers,
                annotations,
                declared,
                located,
            })
    }

    fn dataset(spec: &Spec) -> RdfDataset {
        let mut b = RdfDatasetBuilder::new();
        let node = |b: &mut RdfDatasetBuilder, n: u8| match n {
            0..=2 => b.intern_iri(&format!("http://example.org/n{n}")).unwrap(),
            3..=6 => b
                .intern_blank(&format!("hostile {n}"), BlankScope(u32::from(n % 2)))
                .unwrap(),
            _ => b
                .intern_literal(RdfLiteral::simple(format!("v{n}")))
                .unwrap(),
        };
        // Subjects and graph names are never literals.
        let resource = |n: u8| n % 7;
        let predicate = |b: &mut RdfDatasetBuilder, n: u8| {
            b.intern_iri(&format!("http://example.org/p{n}")).unwrap()
        };
        let mut handles = Vec::new();
        for &(s, p, o, g) in &spec.quads {
            let s = node(&mut b, resource(s));
            let p = predicate(&mut b, p);
            let o = node(&mut b, o);
            let g = g.map(|g| node(&mut b, resource(g)));
            handles.push(b.push_quad_with_handle(s, p, o, g).unwrap());
        }
        for &at in &spec.located {
            if let Some(&handle) = handles.get(at) {
                b.attach_location(handle, RdfLocation::file(format!("source{at}.trig")));
            }
        }
        for &(r, (s, p, o), g) in &spec.reifiers {
            let r = node(&mut b, resource(r));
            let (s, p, o) = (
                node(&mut b, resource(s)),
                predicate(&mut b, p),
                node(&mut b, o),
            );
            let triple = b.intern_triple(s, p, o).unwrap();
            let g = g.map(|g| node(&mut b, resource(g)));
            b.push_reifier_in_graph(r, triple, g).unwrap();
        }
        for &(r, p, o, g) in &spec.annotations {
            let r = node(&mut b, resource(r));
            let p = predicate(&mut b, p);
            let o = node(&mut b, o);
            let g = g.map(|g| node(&mut b, resource(g)));
            b.push_annotation_in_graph(r, p, o, g).unwrap();
        }
        for &graph in &spec.declared {
            let graph = node(&mut b, resource(graph));
            b.declare_named_graph(graph).unwrap();
        }
        std::sync::Arc::try_unwrap(b.freeze().unwrap())
            .unwrap_or_else(|arc| arc.owned_snapshot().unwrap())
    }

    prop_test! {
        /// The consuming relabel returns exactly what the borrowing relabel
        /// returns, on every statement surface: quads with their locations,
        /// reifiers, annotations, graph names and declaration-only blank graphs.
        #[test]
        fn consuming_relabel_equals_borrowing_relabel(spec in spec()) {
            let ds = dataset(&spec);
            let borrowed = super::super::canonical_relabel(
                &ds,
                &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None),
            );
            let consumed = canonical_relabel_consuming(
                ds,
                &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None),
            );
            prop_assert_eq!(format!("{borrowed:?}"), format!("{consumed:?}"));
        }
    }

    /// Segment cutting keeps every row, in order, across the cut boundaries.
    #[test]
    fn draining_yields_rows_in_order_across_segment_cuts() {
        use crate::ir::consume::{Draining, SEGMENT_ROWS};
        for len in [
            0,
            1,
            SEGMENT_ROWS - 1,
            SEGMENT_ROWS,
            SEGMENT_ROWS + 1,
            3 * SEGMENT_ROWS + 7,
        ] {
            let rows: Box<[usize]> = (0..len).collect();
            assert!(Draining::new(rows).eq(0..len), "length {len}");
        }
    }
}
