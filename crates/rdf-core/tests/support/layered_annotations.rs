// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Invented reifiers and annotations spread over sealed layers and a head, and
//! the same effective rows as one source.

use std::sync::Arc;

use purrdf_core::{
    DatasetView, FastSet, GraphMatch, QuadIds, QuadValues, RdfDataset, RdfDatasetBuilder,
    SegmentedBuildLimits, SegmentedBuilder, SegmentedLayer, SegmentedLayerMetadata,
    SegmentedReadLimits, SegmentedResidentHead, SegmentedStack, SegmentedStackQuery, TermFactory,
    TermValue,
};

pub(crate) use purrdf_core::term_fixture::iri;

/// Note predicates, each with at most one annotation of a reifier.
pub(crate) const NOTES: usize = 4;

/// The rows one source adds, by stream, and the older rows it removes.
#[derive(Clone, Default)]
pub(crate) struct Source {
    pub(crate) ordinary: Vec<QuadValues>,
    pub(crate) reifiers: Vec<QuadValues>,
    pub(crate) annotations: Vec<QuadValues>,
    pub(crate) removed: Vec<QuadValues>,
}

pub(crate) fn quad(s: &str, p: &str, o: &str, graph: Option<&str>) -> QuadValues {
    QuadValues {
        s: iri(s),
        p: iri(p),
        o: iri(o),
        g: graph.map(iri),
    }
}

pub(crate) fn declaration(reifier: &str, graph: Option<&str>) -> QuadValues {
    QuadValues {
        s: iri(reifier),
        p: TermValue::iri(purrdf_iri::vocab::rdf::REIFIES),
        o: TermValue::Triple {
            s: iri(&format!("subject/{reifier}")).into(),
            p: iri("states").into(),
            o: iri("value").into(),
        },
        g: graph.map(iri),
    }
}

/// `sealed` layers and a head, oldest first.
///
/// A quarter of the reifiers are declared in the head only and a quarter in the
/// oldest layer only. The annotations of one reifier are in consecutive sources,
/// so some precede its declaration. Each note predicate also has ordinary rows.
///
/// With `removals`, every source after the first removes some annotations of the
/// source before it, the next source writes half of those again, and the head
/// removes the declaration of every fifth reifier it does not declare.
pub(crate) fn sources(sealed: usize, reifiers: usize, removals: bool) -> Vec<Source> {
    let count = sealed + 1;
    let mut sources = vec![Source::default(); count];
    for index in 0..reifiers {
        let name = format!("reifier/{index}");
        let graph = index.is_multiple_of(2).then_some("graph");
        let declared = match index % 4 {
            0 => sealed,
            1 => 0,
            _ => index % count,
        };
        let binding = declaration(&name, graph);
        sources[declared].reifiers.push(binding.clone());
        // Every sixth reifier has no annotation under the last note predicate.
        for note in (0..NOTES).filter(|&note| note + 1 != NOTES || index % 6 != 3) {
            let row = quad(
                &name,
                &format!("note/{note}"),
                &format!("object/{}", (index + note) % 3),
                graph,
            );
            let at = (index + note) % count;
            sources[at].annotations.push(row.clone());
            if removals && note == 1 && index % 3 == 0 && at + 1 < count {
                sources[at + 1].removed.push(row.clone());
                if index % 6 == 0 && at + 2 < count {
                    sources[at + 2].annotations.push(row);
                }
            }
        }
        if removals && index % 5 == 0 && declared < sealed {
            sources[sealed].removed.push(binding);
        }
        sources[index % count].ordinary.push(quad(
            &format!("plain/{index}"),
            &format!("note/{}", index % NOTES),
            "object/0",
            graph,
        ));
    }
    sources
}

/// The effective ordinary, reifier and annotation rows, by the definition of the
/// chronological view: the newest surviving occurrence gives a row its kind, and
/// an annotation whose own source saw a declaration is ordinary once none applies.
pub(crate) fn effective(sources: &[Source]) -> [Vec<QuadValues>; 3] {
    let end = sources.len() - 1;
    let survives = |row: &QuadValues, from: usize, to: usize| {
        !sources[from + 1..=to]
            .iter()
            .any(|source| source.removed.contains(row))
    };
    let declared = |row: &QuadValues, to: usize| {
        (0..=to).any(|at| {
            sources[at].reifiers.iter().any(|binding| {
                binding.s == row.s && binding.g == row.g && survives(binding, at, to)
            })
        })
    };
    let mut rows = [Vec::new(), Vec::new(), Vec::new()];
    let mut seen = FastSet::default();
    let mut bindings = FastSet::default();
    for at in (0..=end).rev() {
        for (annotation, row) in sources[at]
            .annotations
            .iter()
            .map(|row| (true, row))
            .chain(sources[at].ordinary.iter().map(|row| (false, row)))
        {
            if survives(row, at, end) && seen.insert(row.clone()) {
                let lapsed = annotation && declared(row, at) && !declared(row, end);
                rows[if annotation && !lapsed { 2 } else { 0 }].push(row.clone());
            }
        }
        for row in &sources[at].reifiers {
            if survives(row, at, end) && bindings.insert(row.clone()) {
                rows[1].push(row.clone());
            }
        }
    }
    rows
}

pub(crate) fn resident([ordinary, reifiers, annotations]: [&[QuadValues]; 3]) -> Arc<RdfDataset> {
    let mut builder = RdfDatasetBuilder::new();
    for (stream, rows) in [ordinary, reifiers, annotations].into_iter().enumerate() {
        for row in rows {
            let [s, p, o] =
                [&row.s, &row.p, &row.o].map(|term| builder.intern_value(term).unwrap());
            let g = row
                .g
                .as_ref()
                .map(|term| builder.intern_value(term).unwrap());
            match stream {
                0 => builder.push_quad(s, p, o, g).unwrap(),
                1 => builder.push_reifier_in_graph(s, o, g).unwrap(),
                _ => builder.push_annotation_in_graph(s, p, o, g).unwrap(),
            }
        }
    }
    builder.freeze().unwrap()
}

pub(crate) fn metadata(removed: &[QuadValues]) -> SegmentedLayerMetadata {
    let removals = (!removed.is_empty()).then(|| resident([removed, &[], &[]]));
    SegmentedLayerMetadata::new(removals, None).unwrap()
}

pub(crate) fn sealed(
    rows: [&[QuadValues]; 3],
    metadata: SegmentedLayerMetadata,
) -> Arc<SegmentedLayer> {
    let mut builder = SegmentedBuilder::new(
        SegmentedBuildLimits::new(1 << 18, 1 << 26, 1 << 18, 1024, 16).unwrap(),
    )
    .unwrap();
    for (stream, rows) in rows.into_iter().enumerate() {
        for row in rows {
            let mut values = vec![row.s.clone(), row.p.clone(), row.o.clone()];
            values.extend(row.g.clone());
            let mut ids = Vec::with_capacity(4);
            builder.intern_batch(&values, |_, id| ids.push(id)).unwrap();
            let row = QuadIds {
                s: ids[0],
                p: ids[1],
                o: ids[2],
                g: ids.get(3).copied(),
            };
            match stream {
                0 => builder.push_quad(row).unwrap(),
                1 => builder.push_reifier(row.s, row.o, row.g).unwrap(),
                _ => builder.push_annotation(row).unwrap(),
            }
        }
    }
    let image = builder.seal().unwrap();
    let provider = Arc::new(image.provider());
    Arc::new(SegmentedLayer::new(provider, image.receipt().clone(), metadata).unwrap())
}

/// The stack holding `sources`: the last one resident, the others sealed.
pub(crate) fn stack(sources: &[Source], limits: SegmentedReadLimits) -> SegmentedStack {
    let (head, layers) = sources.split_last().unwrap();
    let mut stack = SegmentedStack::default();
    let layers = layers
        .iter()
        .map(|source| {
            sealed(
                [&source.ordinary, &source.reifiers, &source.annotations],
                metadata(&source.removed),
            )
        })
        .collect();
    stack.publish(layers, limits).unwrap();
    let rows = resident([&head.ordinary, &head.reifiers, &head.annotations]);
    stack.set_head(Some(
        SegmentedResidentHead::new(rows, metadata(&head.removed)).unwrap(),
    ));
    stack
}

/// The reads whose candidate rows are annotations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Shape {
    /// Every annotation of each bound reifier.
    Reifier,
    /// The reifiers one annotation predicate and object select, then every
    /// annotation of each.
    Value,
    /// Ordinary rows under a predicate that annotation rows also carry.
    Ordinary,
    /// The selected reifiers that have no annotation under a second predicate.
    Absent,
}

pub(crate) const SHAPES: [Shape; 4] =
    [Shape::Reifier, Shape::Value, Shape::Ordinary, Shape::Absent];

/// The rows `shape` returns, in the order the view returns them.
pub(crate) fn read(
    query: &SegmentedStackQuery<'_>,
    shape: Shape,
    reifiers: usize,
) -> Vec<QuadIds<purrdf_core::GlobalTermId>> {
    let id = |name: &str| query.term_id_by_value(&iri(name)).unwrap();
    let annotations = |s| {
        query
            .annotations_of_with_graph(s)
            .map(move |(p, o, g)| QuadIds { s, p, o, g })
    };
    let selected = || {
        query
            .annotation_quads_for_pattern(id("note/0"), id("object/0"), GraphMatch::Any)
            .collect::<Vec<_>>()
    };
    match shape {
        Shape::Reifier => (0..reifiers)
            .filter_map(|index| id(&format!("reifier/{index}")))
            .flat_map(annotations)
            .collect(),
        Shape::Value => selected()
            .into_iter()
            .flat_map(|row| std::iter::once(row).chain(annotations(row.s)))
            .collect(),
        Shape::Ordinary => query
            .quads_for_pattern(None, id("note/0"), None, GraphMatch::Any)
            .collect(),
        Shape::Absent => {
            let excluded = id(&format!("note/{}", NOTES - 1));
            selected()
                .into_iter()
                .filter(|row| !annotations(row.s).any(|other| Some(other.p) == excluded))
                .collect()
        }
    }
}
