// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The shared corpus of the labelling definition, read back through the
//! view-generic relabelling: every corpus input, as a dataset, as a delta view,
//! as a composite of two sources whose blank labels collide and as the union of
//! the two views, relabels in place exactly as its materialization relabels.

use std::collections::BTreeSet;
use std::sync::Arc;

use super::tests::corpus;
use super::{Direction, Line, Term};
use crate::term_fixture::{empty_dataset, intern_value};
use crate::{
    BlankScope, CANON_CORPUS_POLICY, CanonicalizationControl, CompositeDatasetView, DatasetMut,
    DatasetView, MutableDataset, QuadValues, RdfDataset, RdfDatasetBuilder, RdfTextDirection,
    ScopeBinding, TermBox, TermValue, UnionDatasetView, ViewLimits, canonical_relabel,
    canonical_relabel_view,
};

fn value_of(term: &Term) -> TermValue {
    match term {
        // A corpus IRI is a bare name; the fixture namespace makes it absolute.
        Term::Iri(bytes) => TermValue::Iri(format!(
            "http://example.org/{}",
            String::from_utf8_lossy(bytes)
        )),
        Term::Blank(bytes) => {
            let mut label = String::from("n");
            purrdf_hash::hex::encode_into(bytes, &mut label);
            TermValue::Blank {
                label,
                scope: BlankScope::DEFAULT,
            }
        }
        Term::Literal {
            lexical,
            datatype,
            language,
            direction,
        } => TermValue::Literal {
            lexical_form: String::from_utf8_lossy(lexical).into_owned(),
            datatype: String::from_utf8_lossy(datatype).into_owned(),
            language: language
                .as_ref()
                .map(|tag| String::from_utf8_lossy(tag).into_owned()),
            direction: direction.map(|d| match d {
                Direction::Ltr => RdfTextDirection::Ltr,
                Direction::Rtl => RdfTextDirection::Rtl,
            }),
        },
        Term::Triple(parts) => TermValue::Triple {
            s: TermBox::new(value_of(&parts[0])),
            p: TermBox::new(value_of(&parts[1])),
            o: TermBox::new(value_of(&parts[2])),
        },
    }
}

/// The dataset of a corpus input, or `None` when the input is a labelling input
/// that is not a well-formed dataset (a record line, a literal subject).
fn dataset_of(lines: &[Line]) -> Option<Arc<RdfDataset>> {
    let mut b = RdfDatasetBuilder::new();
    let intern = |b: &mut RdfDatasetBuilder, term: &Term| intern_value(b, &value_of(term));
    for line in lines {
        match line {
            Line::Quad {
                subject,
                predicate,
                object,
                graph,
            } => {
                let (s, p, o) = (
                    intern(&mut b, subject).ok()?,
                    intern(&mut b, predicate).ok()?,
                    intern(&mut b, object).ok()?,
                );
                let g = match graph {
                    Some(g) => Some(intern(&mut b, g).ok()?),
                    None => None,
                };
                b.push_quad(s, p, o, g).ok()?;
            }
            Line::ReifierBinding {
                reifier,
                triple,
                graph,
            } => {
                let (r, t) = (intern(&mut b, reifier).ok()?, intern(&mut b, triple).ok()?);
                let g = match graph {
                    Some(g) => Some(intern(&mut b, g).ok()?),
                    None => None,
                };
                b.push_reifier_in_graph(r, t, g).ok()?;
            }
            Line::Annotation {
                reifier,
                predicate,
                object,
                graph,
                ..
            } => {
                let (r, p, o) = (
                    intern(&mut b, reifier).ok()?,
                    intern(&mut b, predicate).ok()?,
                    intern(&mut b, object).ok()?,
                );
                let g = match graph {
                    Some(g) => Some(intern(&mut b, g).ok()?),
                    None => None,
                };
                b.push_annotation_in_graph(r, p, o, g).ok()?;
            }
            Line::EmptyGraph(graph) => {
                let g = intern(&mut b, graph).ok()?;
                b.declare_named_graph(g).ok()?;
            }
            Line::Record { .. } => return None,
        }
    }
    b.freeze().ok()
}

type Row = (TermValue, TermValue, TermValue, Option<TermValue>);

fn surface<D: DatasetView>(
    view: &D,
) -> (
    BTreeSet<Row>,
    BTreeSet<Row>,
    BTreeSet<Row>,
    BTreeSet<TermValue>,
) {
    let value = |id| view.term_value(id).expect("fixture term resolves");
    let row = |q: crate::QuadIds<D::Id>| (value(q.s), value(q.p), value(q.o), q.g.map(value));
    (
        view.quads().map(row).collect(),
        view.reifier_quads().map(row).collect(),
        view.annotation_quads().map(row).collect(),
        view.named_graphs().map(value).collect(),
    )
}

fn same_relabelling<D: DatasetView>(view: &D, frozen: &RdfDataset, what: &str, index: usize) {
    let generic = canonical_relabel_view(
        view,
        &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None),
    );
    let concrete = canonical_relabel(
        frozen,
        &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None),
    );
    match (generic, concrete) {
        (Ok(generic), Ok(concrete)) => assert_eq!(
            surface(&generic),
            surface(&concrete),
            "{what} of corpus input {index}"
        ),
        (Err(generic), Err(concrete)) => assert_eq!(
            format!("{generic:?}"),
            format!("{concrete:?}"),
            "{what} of corpus input {index}: the refusals differ"
        ),
        (generic, concrete) => panic!(
            "{what} of corpus input {index}: generic {:?} against concrete {:?}",
            generic.map(|_| ()),
            concrete.map(|_| ())
        ),
    }
}

/// Every corpus input that is a dataset relabels through the generic entry as it
/// does through the concrete entry, as a dataset and through each view form.
#[test]
fn the_shared_corpus_relabels_identically_through_every_view() {
    let mut checked = 0;
    for (index, lines) in corpus().iter().enumerate() {
        let Some(dataset) = dataset_of(lines) else {
            continue;
        };
        checked += 1;
        same_relabelling(&*dataset, &dataset, "dataset", index);

        let mut delta = MutableDataset::new(empty_dataset());
        for quad in QuadValues::surface_of(&dataset) {
            delta.insert(quad).unwrap();
        }
        let delta_view = delta.snapshot_view().unwrap();
        let delta_frozen = delta.freeze().unwrap();
        same_relabelling(&delta_view, &delta_frozen, "delta", index);

        let composite =
            CompositeDatasetView::new(vec![dataset.clone(), dataset], ViewLimits::default())
                .unwrap();
        let composite_frozen = composite.materialize().unwrap();
        same_relabelling(&composite, &composite_frozen, "composite", index);

        let union = UnionDatasetView::new(
            &delta_view,
            &composite,
            (ScopeBinding::Independent, ScopeBinding::Independent),
            ViewLimits::default(),
        )
        .unwrap();
        let union_frozen = RdfDataset::union(&[&delta_frozen, &composite_frozen]).unwrap();
        same_relabelling(&union, &union_frozen, "union", index);
    }
    assert!(checked >= 10, "only {checked} corpus inputs were datasets");
}
