// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::num::NonZeroU64;
use core::ops::ControlFlow;
use purrdf_lex::allocation::{Admission, Memory};

use super::source::SourceIndex;
use super::tree::{BlockCache, Family, FamilyTree, Key, Record, Target};
use super::{FamilyRoot, NativeManifest, NativeTermKey, QuadOrder, ScanEvidence};
use crate::v2::fields::push;
use crate::v2::snapshot::{
    AcceptedSnapshot, NativeReconstruction, SelectedSnapshot, SnapshotError, SnapshotProjection,
    SnapshotRangeInput, SnapshotReader,
};

/// A graph slot over the local dictionary of the selected manifest.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NativeGraphScope {
    /// Any graph, including the default graph.
    #[default]
    Any,
    /// The default graph alone.
    Default,
    /// One named graph from this dictionary.
    Named(NonZeroU64),
    /// A graph variable matches named graphs only.
    NamedOnly,
}

/// A rank pattern. The three slots have subject, predicate and object order.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NativePattern {
    /// A missing slot admits every term in that position.
    pub slots: [Option<NonZeroU64>; 3],
    /// Dataset or graph restriction for this scan.
    pub graph: NativeGraphScope,
}

impl NativePattern {
    pub(super) fn ranks(self) -> [Option<u64>; 4] {
        let [s, p, o] = self.slots.map(|value| value.map(NonZeroU64::get));
        let graph = match self.graph {
            NativeGraphScope::Default => Some(0),
            NativeGraphScope::Named(id) => Some(id.get()),
            _ => None,
        };
        [s, p, o, graph]
    }

    pub(super) fn excluded_by(self, counts: [u64; 3]) -> bool {
        counts[1] == 0
            || self.ranks().into_iter().flatten().any(|id| id > counts[0])
            || (counts[2] == 0
                && matches!(
                    self.graph,
                    NativeGraphScope::Named(_) | NativeGraphScope::NamedOnly
                ))
    }

    pub(super) fn bounds(self, order: QuadOrder) -> Target<'static> {
        let ranks = self.ranks();
        let mut lower = [0; 4];
        let mut upper = [u64::MAX; 4];
        for (index, slot) in order.permutation().into_iter().enumerate() {
            if let Some(rank) = ranks[slot] {
                lower[index] = rank;
                upper[index] = rank;
            } else {
                if slot == 3 && self.graph == NativeGraphScope::NamedOnly {
                    lower[index] = 1;
                }
                break;
            }
        }
        Target::Keys(Key::Quad(lower), Key::Quad(upper))
    }
}

/// Which conclusion the retained evidence supports for this exact operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeAnswerGrade {
    /// Every matching row was returned.
    Exact,
    /// Complete deciding evidence excluded a match.
    Absent,
    /// A deciding block or output allowance was unavailable.
    Incomplete,
    /// The requested physical permutation was not advertised.
    UnsupportedOrder,
}

/// Verified observations over one authorized native manifest and its deciding ranges.
#[derive(Debug)]
pub struct NativeAnswer<T> {
    /// Completeness of these observations for the requested operation.
    pub grade: NativeAnswerGrade,
    /// Observed records in the requested order.
    pub rows: Vec<T>,
    /// Verified and unresolved native payloads for this answer.
    pub evidence: ScanEvidence,
}

impl NativeManifest<'_> {
    /// Advertised order with the longest consecutive prefix of bound slots.
    /// Equal prefix lengths prefer a named-graph interval when applicable, then the smaller order code.
    #[must_use]
    pub fn preferred_order(&self, pattern: NativePattern) -> QuadOrder {
        let bound = pattern.ranks();
        self.orders()
            .min_by_key(|order| {
                let length = order
                    .permutation()
                    .into_iter()
                    .take_while(|&i| bound[i].is_some())
                    .count();
                let named_range = pattern.graph == NativeGraphScope::NamedOnly
                    && order.permutation().get(length) == Some(&3);
                (core::cmp::Reverse(length), !named_range, *order as u8)
            })
            .expect("every admitted manifest includes the four required permutations")
    }

    pub(super) fn bound(&self, expected: &SelectedSnapshot<'_>) -> bool {
        let actual = self.selection.binding();
        expected.state == actual.state
            && expected.manifest == actual.manifest.digest
            && expected.dataset == self.selection.dataset()
            && expected.quad_count == self.selection.counts()[1]
            && expected.scope.layout_revision == 1
            && actual.variant == expected.scope.projection
            && self
                .roots
                .iter()
                .enumerate()
                .filter_map(|(id, root)| root.map(|_| id as u8))
                .eq(expected.scope.families.iter().copied())
    }

    /// Check the actual offered layout against the independently resolved P3 projection.
    ///
    /// The caller associates the supplied projection with the expected history. Only a
    /// completed reconstruction can establish agreement or a known disagreement.
    /// # Errors
    /// Returns a binding mismatch, structural or transport failure, or a missing deciding block.
    pub fn reconstruct<'a, R: SnapshotRangeInput>(
        &self,
        reader: &mut SnapshotReader<R>,
        expected: SelectedSnapshot<'a>,
        projection: &SnapshotProjection,
    ) -> Result<NativeReconstruction<'a>, SnapshotError> {
        if !self.bound(&expected)
            || *projection.state() != expected.state
            || projection.variant() != self.selection.binding().variant
        {
            return Err(SnapshotError::Selector);
        }
        let mut source = SourceIndex::new(projection)?;
        let agrees = self.matches_source(reader, projection, &mut source)?;
        Ok(NativeReconstruction {
            selection: expected,
            agrees,
        })
    }

    pub(super) fn matches_source<R: SnapshotRangeInput>(
        &self,
        reader: &mut SnapshotReader<R>,
        projection: &SnapshotProjection,
        source: &mut SourceIndex<'_>,
    ) -> Result<bool, SnapshotError> {
        let mut agrees = self.selection.dataset() == *projection.dataset_digest()
            && self.selection.counts()
                == [
                    source.terms.len() as u64,
                    source.quads.len() as u64,
                    source.graphs.len() as u64,
                ];
        let families = [Family::Terms, Family::Graphs]
            .into_iter()
            .chain(self.orders().map(Family::Quads));
        for family in families {
            if let Family::Quads(order) = family {
                source.quads.sort_unstable_by_key(|&q| order.key(q));
            }
            let checked = self.walk(reader, family, Target::All, &mut |ordinal, record| {
                let i = usize::try_from(ordinal).ok();
                agrees &= match record {
                    Record::Term(key) => i
                        .and_then(|i| source.terms.get(i))
                        .is_some_and(|&(k, _)| k == key),
                    Record::Graph(id, count) => {
                        i.and_then(|i| source.graphs.get(i)) == Some(&(id, count))
                    }
                    Record::BlankMapping(..) => return Err(SnapshotError::Structure),
                    Record::Quad(row) => i.and_then(|i| source.quads.get(i)) == Some(&row),
                };
                Ok(ControlFlow::Continue(()))
            })?;
            if let Some(missing) = checked.missing.first() {
                return Err(if missing.capacity {
                    SnapshotError::Capacity
                } else {
                    SnapshotError::Withheld
                });
            }
        }
        Ok(agrees)
    }

    /// Open this layout's dictionary and named graph inventory under its accepted derivation.
    ///
    /// # Errors
    /// Returns a selector mismatch if the supplied certification belongs to another layout.
    pub fn dictionary(
        &self,
        accepted: &AcceptedSnapshot<'_>,
    ) -> Result<NativeDictionary<'_>, SnapshotError> {
        if !self.bound(accepted.selection()) {
            return Err(SnapshotError::Selector);
        }
        Ok(NativeDictionary {
            terms: self.family(Family::Terms).ok_or(SnapshotError::Structure)?,
            graphs: self
                .family(Family::Graphs)
                .ok_or(SnapshotError::Structure)?,
        })
    }
}

/// Certified P10 bytewise term ranks and named graph inventory for a layout or an entire shard set.
#[derive(Debug)]
pub struct NativeDictionary<'a> {
    pub(super) terms: FamilyTree<'a>,
    pub(super) graphs: FamilyTree<'a>,
}

impl FamilyTree<'_> {
    fn answer<R: SnapshotRangeInput, T>(
        self,
        reader: &mut SnapshotReader<R>,
        cache: Option<&mut BlockCache>,
        target: Target<'_>,
        max_rows: usize,
        project: impl FnMut(u64, Record<'_>) -> Option<T>,
    ) -> Result<NativeAnswer<T>, SnapshotError> {
        self.answer_in(reader, cache, target, max_rows, project, |rows, row| {
            Ok(push(rows, row)?)
        })
    }

    fn answer_in<R: SnapshotRangeInput, T>(
        self,
        reader: &mut SnapshotReader<R>,
        cache: Option<&mut BlockCache>,
        target: Target<'_>,
        max_rows: usize,
        mut project: impl FnMut(u64, Record<'_>) -> Option<T>,
        mut append: impl FnMut(&mut Vec<T>, T) -> Result<(), SnapshotError>,
    ) -> Result<NativeAnswer<T>, SnapshotError> {
        let mut rows = Vec::new();
        let evidence = self.read(reader, cache, target, &mut |_, ordinal, record| {
            if let Some(row) = project(ordinal, record) {
                if rows.len() < max_rows {
                    append(&mut rows, row)?;
                } else {
                    return Ok(ControlFlow::Break(()));
                }
            }
            Ok(ControlFlow::Continue(()))
        })?;
        let grade = if evidence.output_limited || !evidence.missing.is_empty() {
            NativeAnswerGrade::Incomplete
        } else if rows.is_empty() {
            NativeAnswerGrade::Absent
        } else {
            NativeAnswerGrade::Exact
        };
        Ok(NativeAnswer {
            grade,
            rows,
            evidence,
        })
    }
}

impl NativeDictionary<'_> {
    /// Find a scalar or a triple with previously resolved components in this dictionary.
    ///
    /// # Errors
    /// Returns invalid certification, malformed evidence, resource or transport failure.
    pub fn term_rank<R: SnapshotRangeInput>(
        &self,
        reader: &mut SnapshotReader<R>,
        term: NativeTermKey<'_>,
    ) -> Result<NativeAnswer<u64>, SnapshotError> {
        self.rank_with_cache(reader, term, None)
    }

    pub(super) fn rank_with_cache<R: SnapshotRangeInput>(
        &self,
        reader: &mut SnapshotReader<R>,
        term: NativeTermKey<'_>,
        cache: Option<&mut BlockCache>,
    ) -> Result<NativeAnswer<u64>, SnapshotError> {
        self.terms.answer(
            reader,
            cache,
            Target::Keys(Key::Term(term), Key::Term(term)),
            1,
            |ordinal, _| Some(ordinal + 1),
        )
    }

    /// Read one compact dictionary key. Triple terms retain their three direct
    /// component ranks. Borrowed lexical bytes are valid only inside the visitor.
    ///
    /// # Errors
    /// Returns malformed evidence, transport or allocation failure.
    pub fn with_term_key<R: SnapshotRangeInput, T>(
        &self,
        reader: &mut SnapshotReader<R>,
        rank: NonZeroU64,
        mut visit: impl FnMut(NativeTermKey<'_>) -> T,
    ) -> Result<NativeAnswer<T>, SnapshotError> {
        if rank.get() > self.terms.count {
            let mut evidence = ScanEvidence::default();
            push(&mut evidence.verified, self.terms.manifest)?;
            return Ok(NativeAnswer {
                grade: NativeAnswerGrade::Absent,
                rows: Vec::new(),
                evidence,
            });
        }
        self.terms.answer(
            reader,
            None,
            Target::Rank(rank.get() - 1),
            1,
            |_, record| {
                if let Record::Term(term) = record {
                    Some(visit(term))
                } else {
                    None
                }
            },
        )
    }

    /// Enumerate named graphs and their counts, or check one exact named graph rank.
    ///
    /// # Errors
    /// Returns invalid certification, malformed evidence, resource or transport failure.
    pub fn graph_inventory<R: SnapshotRangeInput>(
        &self,
        reader: &mut SnapshotReader<R>,
        graph: Option<NonZeroU64>,
        max_rows: usize,
    ) -> Result<NativeAnswer<(u64, u64)>, SnapshotError> {
        self.graph_inventory_by(reader, graph, max_rows, |rows, row| Ok(push(rows, row)?))
    }

    /// Read the named graph inventory with caller-admitted output row storage.
    ///
    /// # Errors
    /// Returns the same failures as `graph_inventory`, or a storage refusal.
    pub fn graph_inventory_with_row_memory<R: SnapshotRangeInput, A: Admission>(
        &self,
        reader: &mut SnapshotReader<R>,
        graph: Option<NonZeroU64>,
        max_rows: usize,
        output: &mut Memory<'_, A>,
    ) -> Result<NativeAnswer<(u64, u64)>, SnapshotError> {
        self.graph_inventory_by(reader, graph, max_rows, |rows, row| {
            output.push(rows, row).map_err(SnapshotError::Storage)
        })
    }

    fn graph_inventory_by<R: SnapshotRangeInput>(
        &self,
        reader: &mut SnapshotReader<R>,
        graph: Option<NonZeroU64>,
        max_rows: usize,
        append: impl FnMut(&mut Vec<(u64, u64)>, (u64, u64)) -> Result<(), SnapshotError>,
    ) -> Result<NativeAnswer<(u64, u64)>, SnapshotError> {
        let target = graph.map_or(Target::All, |n| {
            Target::Keys(Key::Graph(n.get()), Key::Graph(n.get()))
        });
        self.graphs.answer_in(
            reader,
            None,
            target,
            max_rows,
            |_, record| match record {
                Record::Graph(id, count) => Some((id, count)),
                _ => None,
            },
            append,
        )
    }
}

impl NativeManifest<'_> {
    /// Read every deciding interval in one advertised order and apply all residual slots.
    ///
    /// # Errors
    /// Returns invalid certification, malformed evidence, resource or transport failure.
    pub fn scan<R: SnapshotRangeInput>(
        &self,
        reader: &mut SnapshotReader<R>,
        accepted: &AcceptedSnapshot<'_>,
        order: QuadOrder,
        pattern: NativePattern,
        max_rows: usize,
    ) -> Result<NativeAnswer<[u64; 4]>, SnapshotError> {
        if !self.bound(accepted.selection()) {
            return Err(SnapshotError::Selector);
        }
        let tree = self.family(Family::Quads(order));
        if tree.is_none() || pattern.excluded_by(self.selection.counts()) {
            let mut evidence = ScanEvidence::default();
            push(
                &mut evidence.verified,
                self.selection.binding().manifest.digest,
            )?;
            return Ok(NativeAnswer {
                grade: if tree.is_none() {
                    NativeAnswerGrade::UnsupportedOrder
                } else {
                    NativeAnswerGrade::Absent
                },
                rows: Vec::new(),
                evidence,
            });
        }
        let mut preliminary = ScanEvidence::default();
        if let NativeGraphScope::Named(graph) = pattern.graph
            && (pattern.slots == [None; 3] || matches!(self.roots[1], Some(FamilyRoot::Inline(_))))
        {
            // A checked inventory proves an explicitly empty or absent graph in one
            // lookup. Other slot constraints can have a cheaper direct quad prefix.
            let graph = self
                .dictionary(accepted)?
                .graph_inventory(reader, Some(graph), 1)?;
            if graph.grade == NativeAnswerGrade::Absent || matches!(graph.rows.as_slice(), [(_, 0)])
            {
                return Ok(NativeAnswer {
                    grade: NativeAnswerGrade::Absent,
                    rows: Vec::new(),
                    evidence: graph.evidence,
                });
            }
            // A complete quad range can decide this query independently of any
            // missing optional inventory. Retain the blocks actually verified.
            preliminary = graph.evidence;
            preliminary.missing.clear();
        }
        let slots = pattern.ranks();
        let mut answer = tree.ok_or(SnapshotError::Structure)?.answer(
            reader,
            None,
            pattern.bounds(order),
            max_rows,
            |_, record| {
                let Record::Quad(row) = record else {
                    return None;
                };
                (slots
                    .into_iter()
                    .zip(row)
                    .all(|(slot, n)| slot.is_none_or(|bound| bound == n))
                    && (pattern.graph != NativeGraphScope::NamedOnly || row[3] != 0))
                    .then_some(row)
            },
        )?;
        if !preliminary.verified.is_empty() {
            preliminary.append(answer.evidence)?;
            answer.evidence = preliminary;
        }
        Ok(answer)
    }
}
