// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::num::NonZeroU64;

use super::{NativeLiteralForm, NativeTermKey, SnapshotError};
use crate::FastMap;
use crate::v2::fields::push;
use crate::v2::snapshot::SnapshotProjection;
use crate::v2::{Line, LiteralDirection, RdfFold, Term, TermId};

/// Independent expected rows, shared by the writer and the complete QS-6 comparison.
pub(in crate::v2::snapshot) struct SourceIndex<'a> {
    pub terms: Vec<(NativeTermKey<'a>, TermId)>,
    pub graphs: Vec<(u64, u64)>,
    pub quads: Vec<[u64; 4]>,
}

impl<'a> SourceIndex<'a> {
    pub(in crate::v2::snapshot) fn new(
        projection: &'a SnapshotProjection,
    ) -> Result<Self, SnapshotError> {
        let fold = projection.import();
        let mut ranks = Vec::new();
        ranks.try_reserve_exact(fold.terms().len())?;
        ranks.resize(fold.terms().len(), u64::MAX);
        // Datatype IRIs are held by the fold even when they occur only inside literals.
        // Only actual quad slots, graph names and triple components get dictionary IDs.
        for line in fold.lines() {
            match line {
                Line::Quad(slots, graph) => {
                    for id in slots.into_iter().chain(graph) {
                        ranks[id.index()] = 0;
                    }
                }
                Line::EmptyGraph(id) => ranks[id.index()] = 0,
                _ => return Err(SnapshotError::Structure),
            }
        }
        for (index, term) in fold.terms().enumerate().rev() {
            if ranks[index] == 0
                && let Term::Triple(slots) = term
            {
                for id in slots {
                    ranks[id.index()] = 0;
                }
            }
        }
        let mut by_depth = Vec::new();
        for (i, term) in fold.terms().enumerate() {
            if ranks[i] != 0 {
                continue;
            }
            if let Term::Triple(slots) = term {
                let [s, p, o] = slots.map(|id| ranks[id.index()]);
                ranks[i] = 1 + s.max(p).max(o);
            }
            push(&mut by_depth, (ranks[i], TermId::from_index(i)))?;
        }
        by_depth.sort_unstable_by_key(|(depth, _)| *depth);
        let mut terms = Vec::new();
        terms.try_reserve_exact(by_depth.len())?;
        for group in by_depth.chunk_by(|a, b| a.0 == b.0) {
            let first = terms.len();
            for &(depth, id) in group {
                let key = term_key(projection, fold, &ranks, depth, id)?;
                terms.push((key, id));
            }
            terms[first..].sort_unstable_by_key(|&(key, _)| key);
            for (offset, &(_, id)) in terms[first..].iter().enumerate() {
                ranks[id.index()] = (first + offset + 1) as u64;
            }
        }
        drop(by_depth);

        let mut quads = Vec::new();
        quads.try_reserve_exact(projection.quad_count())?;
        let mut graph_counts = FastMap::default();
        for line in fold.lines() {
            let (graph, increment) = match line {
                Line::Quad([s, p, o], graph) => {
                    let graph = graph.map_or(0, |id| ranks[id.index()]);
                    quads.push([ranks[s.index()], ranks[p.index()], ranks[o.index()], graph]);
                    if graph == 0 {
                        continue;
                    }
                    (graph, 1)
                }
                Line::EmptyGraph(id) => (ranks[id.index()], 0),
                _ => return Err(SnapshotError::Structure),
            };
            if let Some(count) = graph_counts.get_mut(&graph) {
                *count += increment;
            } else {
                graph_counts.try_reserve(1)?;
                graph_counts.insert(graph, increment);
            }
        }
        let mut graphs = Vec::new();
        graphs.try_reserve_exact(graph_counts.len())?;
        graphs.extend(graph_counts);
        graphs.sort_unstable_by_key(|&(id, _)| id);
        Ok(Self {
            terms,
            graphs,
            quads,
        })
    }
}

fn term_key<'a>(
    projection: &'a SnapshotProjection,
    fold: &'a RdfFold,
    ranks: &[u64],
    depth: u64,
    id: TermId,
) -> Result<NativeTermKey<'a>, SnapshotError> {
    Ok(match fold.term(id).ok_or(SnapshotError::Structure)? {
        Term::Iri(s) => NativeTermKey::Iri(s),
        Term::Typed { lexical, datatype } => {
            let Some(Term::Iri(iri)) = fold.term(*datatype) else {
                return Err(SnapshotError::Structure);
            };
            NativeTermKey::Literal(lexical, NativeLiteralForm::Typed, iri)
        }
        Term::Language {
            lexical,
            direction,
            language,
        } => NativeTermKey::Literal(
            lexical,
            match direction {
                None => NativeLiteralForm::Language,
                Some(LiteralDirection::LeftToRight) => NativeLiteralForm::LeftToRight,
                Some(LiteralDirection::RightToLeft) => NativeLiteralForm::RightToLeft,
            },
            language,
        ),
        Term::Blank { .. } => NativeTermKey::Blank(
            projection
                .blank_position(id)
                .ok_or(SnapshotError::Structure)?,
        ),
        Term::Triple(ids) => {
            let nonzero = |n| NonZeroU64::new(n).ok_or(SnapshotError::Structure);
            let [s, p, o] = ids.map(|id| nonzero(ranks[id.index()]));
            NativeTermKey::Triple(nonzero(depth)?, [s?, p?, o?])
        }
    })
}
