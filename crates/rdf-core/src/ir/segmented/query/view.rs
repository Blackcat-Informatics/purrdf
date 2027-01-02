// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Effective chronological streams over source-local, lazily addressed values.

use super::super::SegmentedTermGuard;
use super::super::statement_index::Key;
use super::memo::{Address, LapsedSpan};
use super::{
    DatasetView, GlobalTermId, HashTable, QueryStorage, RdfDataset, SegmentedError,
    SegmentedOperation, SegmentedSession, SegmentedStackQuery, SegmentedStackSnapshot,
    SegmentedStackSource, StorageError, TermId, TermValue, WorkspaceReservation, hash_of,
    lock_read_state, reserve_table_with_memory,
};
use crate::ir::mutable::{StatementKind, classify_statement};
use crate::{
    FallibleDatasetView, GraphMatch, ProbePattern, QuadIds, RdfStoreCapabilities,
    StatementIndexSupport, StatisticsAccuracy, StatisticsStream, TermGuard, TermRef,
    ViewOperationStatus,
};

#[derive(Debug)]
enum SourceGuard<'a> {
    Sealed(SegmentedTermGuard),
    Resident(TermRef<'a>),
}

impl SourceGuard<'_> {
    fn term(&self) -> TermRef<'_, u64> {
        match self {
            Self::Sealed(guard) => guard.term().map_ids(GlobalTermId::index),
            Self::Resident(term) => term.map_ids(local_index),
        }
    }
}

/// Original source pin with translated datatype or triple component identities.
/// Strings remain borrowed from that source for the guard's entire lifetime.
#[derive(Debug)]
pub struct SegmentedStackTermGuard<'a> {
    source: SourceGuard<'a>,
    children: [GlobalTermId; 3],
}

impl TermGuard<GlobalTermId> for SegmentedStackTermGuard<'_> {
    fn term(&self) -> TermRef<'_, GlobalTermId> {
        let mut position = 0;
        self.source.term().map_ids(|_| {
            let id = self.children[position];
            position += 1;
            id
        })
    }
}

fn local_index(id: TermId) -> u64 {
    u64::from(id.raw() - 1)
}

/// A dictionary of the stack, addressed by zero-based local index.
pub(super) trait SourceDictionary: DatasetView {
    fn local_id(index: u64) -> Result<Self::Id, SegmentedError>;
    fn index(id: Self::Id) -> u64;
    fn failure(error: Self::ReadError) -> SegmentedError;
}

impl SourceDictionary for SegmentedSession {
    fn local_id(index: u64) -> Result<GlobalTermId, SegmentedError> {
        GlobalTermId::from_index(index).map_err(|error| StorageError::from(error).into())
    }

    fn index(id: GlobalTermId) -> u64 {
        id.index()
    }

    fn failure(error: SegmentedError) -> SegmentedError {
        error
    }
}

impl SourceDictionary for RdfDataset {
    fn local_id(index: u64) -> Result<TermId, SegmentedError> {
        let index = u32::try_from(index).map_err(|_| SegmentedError::AddressExhausted)?;
        TermId::from_index(index).map_err(|error| StorageError::from(error).into())
    }

    fn index(id: TermId) -> u64 {
        local_index(id)
    }

    fn failure(error: std::convert::Infallible) -> SegmentedError {
        match error {}
    }
}

/// `pattern` in a source's own identifiers. A term the source does not have rules
/// out every row, so the terms after it are not looked up.
fn translate_probe<I>(
    pattern: ProbePattern<GlobalTermId>,
    mut lookup: impl FnMut(GlobalTermId) -> Result<Option<I>, SegmentedError>,
) -> Result<Option<ProbePattern<I>>, SegmentedError> {
    let Some([s, p, o]) = translate_components([pattern.s, pattern.p, pattern.o], &mut lookup)?
    else {
        return Ok(None);
    };
    let g = match pattern.g {
        GraphMatch::Any => GraphMatch::Any,
        GraphMatch::Default => GraphMatch::Default,
        GraphMatch::Named(id) => {
            let Some(id) = lookup(id)? else {
                return Ok(None);
            };
            GraphMatch::Named(id)
        }
    };
    Ok(Some(ProbePattern { s, p, o, g }))
}

type StructuralProbe<I> = (GraphMatch<I>, [Option<I>; 3]);

fn translate_structural<I>(
    pattern: ProbePattern<GlobalTermId>,
    components: [Option<GlobalTermId>; 3],
    mut lookup: impl FnMut(GlobalTermId) -> Result<Option<I>, SegmentedError>,
) -> Result<Option<StructuralProbe<I>>, SegmentedError> {
    let Some(pattern) = translate_probe(pattern, &mut lookup)? else {
        return Ok(None);
    };
    Ok(translate_components(components, lookup)?.map(|components| (pattern.g, components)))
}

// A physical origin has only one backing reader, and a keyed probe uses
// either the posting cursor or a scan. Keep the alternatives out of the
// same iterator frame, including when compiled without optimization.
enum SelectedRows<A, B> {
    First(A),
    Second(B),
}

impl<A: Iterator, B: Iterator<Item = A::Item>> Iterator for SelectedRows<A, B> {
    type Item = A::Item;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::First(rows) => rows.next(),
            Self::Second(rows) => rows.next(),
        }
    }
}

fn translate_components<I>(
    components: [Option<GlobalTermId>; 3],
    mut lookup: impl FnMut(GlobalTermId) -> Result<Option<I>, SegmentedError>,
) -> Result<Option<[Option<I>; 3]>, SegmentedError> {
    let mut translated = [const { None }; 3];
    for (slot, component) in translated.iter_mut().zip(components) {
        if let Some(component) = component {
            let Some(id) = lookup(component)? else {
                return Ok(None);
            };
            *slot = Some(id);
        }
    }
    Ok(Some(translated))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stream {
    Ordinary,
    Reifier,
    Annotation,
}

struct Seen<T> {
    entries: HashTable<T>,
    storage: QueryStorage,
}

impl<T: Eq + std::hash::Hash> Seen<T> {
    fn new(operation: &SegmentedOperation) -> Result<Self, SegmentedError> {
        Ok(Self {
            entries: HashTable::new(),
            storage: QueryStorage::new(operation)?,
        })
    }

    fn insert(&mut self, value: T) -> Result<bool, SegmentedError> {
        let hash = hash_of(&value);
        if self.entries.find(hash, |other| *other == value).is_some() {
            return Ok(false);
        }
        let next = self
            .entries
            .len()
            .checked_add(1)
            .ok_or(StorageError::SizeOverflow)?;
        self.storage
            .run(|memory| reserve_table_with_memory(&mut self.entries, next, hash_of, memory))?;
        self.entries.insert_unique(hash, value, hash_of);
        Ok(true)
    }
}

/// The merged spans that one declaration check holds without a reservation.
///
/// Two merged spans have at least one source between them, and the last one ends
/// at a later source that removes, so a stack of `n` sources has at most `n / 2`.
/// This holds every span of sixteen sealed layers under a head. In a deeper stack
/// more spans need a declaration written and removed in turn nine times.
pub(super) const LAPSED_SPANS: usize = 8;

/// The spans over which removed declarations of one reifier applied, merged as
/// they arrive in ascending order of their first source.
///
/// The first `LAPSED_SPANS` are held inline and charge nothing. Only those after
/// them go to a list on the query's live-byte account. The list reserves as any
/// workspace does: it takes the memo's bytes first, and then it can evict a block.
///
/// Only the memo needs the spans. A residency refusal of the list therefore gives
/// up all of them, and the check that collects them goes on to the same answer.
#[derive(Default)]
pub(super) struct Lapsed {
    inline: [LapsedSpan; LAPSED_SPANS],
    len: usize,
    // The list dies before its admission owner.
    list: Vec<LapsedSpan>,
    storage: Option<QueryStorage>,
    refused: bool,
}

impl Lapsed {
    pub(super) fn push(
        &mut self,
        span: LapsedSpan,
        operation: &SegmentedOperation,
    ) -> Result<(), SegmentedError> {
        if self.refused {
            return Ok(());
        }
        let last = match self.list.last_mut() {
            Some(last) => Some(last),
            None => self.inline[..self.len].last_mut(),
        };
        if let Some(last) = last
            && span.start <= last.end
        {
            last.end = last.end.max(span.end);
            return Ok(());
        }
        if let Some(free) = self.inline.get_mut(self.len) {
            *free = span;
            self.len += 1;
            return Ok(());
        }
        let storage = match &mut self.storage {
            Some(storage) => storage,
            storage => storage.insert(QueryStorage::new(operation)?),
        };
        match storage.run(|memory| memory.reserve_for_push(&mut self.list)) {
            Ok(()) => self.list.push(span),
            Err(SegmentedError::Residency { .. } | SegmentedError::PinnedBlocks) => {
                self.list = Vec::new();
                self.storage = None;
                self.refused = true;
            }
            Err(error) => return Err(error),
        }
        Ok(())
    }

    /// Every span, in two ascending parts, or `None` when they were given up.
    pub(super) fn spans(&self) -> Option<[&[LapsedSpan]; 2]> {
        (!self.refused).then_some([&self.inline[..self.len], &self.list])
    }
}

impl SegmentedStackQuery<'_> {
    pub(super) fn source_at(&self, layer: usize) -> SegmentedStackSource {
        if layer == self.sessions.len() {
            SegmentedStackSource::Head
        } else {
            SegmentedStackSource::Layer(layer)
        }
    }

    pub(super) fn source_count(&self) -> usize {
        self.sessions.len() + usize::from(self.snapshot.head.is_some())
    }

    pub(super) fn translate_pattern<D: SourceDictionary>(
        &self,
        source: &D,
        origin: SegmentedStackSource,
        pattern: ProbePattern<GlobalTermId>,
    ) -> Result<Option<ProbePattern<D::Id>>, SegmentedError> {
        translate_probe(pattern, |id| self.translate_term(source, origin, id))
    }

    /// The local address of a query term in `source`, or `None` where that
    /// dictionary does not have it. The lookup by value runs once for each term
    /// and source while the memo has room for the answer.
    fn translate_term<D: SourceDictionary>(
        &self,
        source: &D,
        origin: SegmentedStackSource,
        id: GlobalTermId,
    ) -> Result<Option<D::Id>, SegmentedError> {
        // IDs originally imported from this source already carry its exact
        // local address, so no value materialization or reverse lookup is needed.
        let original = {
            let identities = lock_read_state(&self.identities);
            usize::try_from(id.index())
                .ok()
                .and_then(|index| identities.representatives.get(index))
                .map(|representative| representative.term)
        };
        if let Some(term) = original.filter(|term| term.source == origin) {
            return D::local_id(term.index).map(Some);
        }
        if let Some(known) = self
            .operation
            .with_memo(|memo| Ok(memo.translation(self.view, origin, id)))?
        {
            return match known {
                Address::Local(index) => D::local_id(index).map(Some),
                Address::Absent => Ok(None),
            };
        }
        let value = self.term_value(id)?;
        let found = source.term_id_by_value(value.value()).map_err(D::failure)?;
        drop(value);
        self.operation.with_memo(|memo| {
            #[cfg(test)]
            {
                memo.work.0 += 1;
            }
            let address = found.map_or(Address::Absent, |local| Address::Local(D::index(local)));
            memo.remember_translation(self.view, origin, id, address)
        })?;
        Ok(found)
    }

    fn rows_from<'a, I: crate::ViewTermId, P: 'a, R: Iterator<Item = QuadIds<I>> + 'a>(
        &'a self,
        origin: SegmentedStackSource,
        rows: impl Fn(P) -> R + 'a,
        pattern: Result<Option<P>, SegmentedError>,
        index: impl Fn(I) -> u64 + Copy + 'a,
    ) -> impl Iterator<Item = QuadIds<GlobalTermId>> + 'a {
        let pattern = pattern
            .or_else(|error| self.operation.fail(error))
            .ok()
            .flatten();
        pattern.into_iter().flat_map(rows).map_while(move |row| {
            let translate = || {
                Ok(QuadIds {
                    s: self.intern_source_term(origin, index(row.s))?,
                    p: self.intern_source_term(origin, index(row.p))?,
                    o: self.intern_source_term(origin, index(row.o))?,
                    g: row
                        .g
                        .map(|id| self.intern_source_term(origin, index(id)))
                        .transpose()?,
                })
            };
            translate().or_else(|error| self.operation.fail(error)).ok()
        })
    }

    fn physical_rows(
        &self,
        origin: SegmentedStackSource,
        stream: Stream,
        pattern: ProbePattern<GlobalTermId>,
    ) -> impl Iterator<Item = QuadIds<GlobalTermId>> + '_ {
        self.physical_rows_range(
            origin,
            stream,
            pattern,
            None::<crate::AnnotationValueRange<'_>>,
        )
    }

    fn physical_rows_range<'a, R: crate::AnnotationRangeSource + 'a>(
        &'a self,
        origin: SegmentedStackSource,
        stream: Stream,
        pattern: ProbePattern<GlobalTermId>,
        values: Option<R>,
    ) -> impl Iterator<Item = QuadIds<GlobalTermId>> + 'a {
        if let SegmentedStackSource::Layer(index) = origin {
            return SelectedRows::First(
                self.sessions
                    .get(index)
                    .into_iter()
                    // The authenticated table count decides emptiness before a bound
                    // pattern needs any dictionary or reverse-index reads.
                    .filter(move |source| {
                        self.operation.ready().is_ok() && source.has_stream_rows(stream as usize)
                    })
                    .flat_map(move |source| {
                        let values = values.clone();
                        let translated = self.translate_pattern(source, origin, pattern);
                        self.rows_from(
                            origin,
                            move |pattern| {
                                let key = if values.is_some() || pattern.s.is_some() {
                                    None
                                } else {
                                    match stream {
                                        Stream::Ordinary => None,
                                        Stream::Reifier => {
                                            pattern.o.map(|id| Key::target(id.index()))
                                        }
                                        Stream::Annotation => Key::annotation(pattern.p, pattern.o),
                                    }
                                };
                                if let Some(indexed) = key
                                    .and_then(|key| source.indexed_statement_rows(key, pattern.g))
                                {
                                    SelectedRows::First(
                                        indexed.filter(move |row| {
                                            pattern.p.is_none_or(|id| row.p == id)
                                        }),
                                    )
                                } else {
                                    SelectedRows::Second(source.stream_range(
                                        stream as usize,
                                        (pattern.s, pattern.p, pattern.o, pattern.g),
                                        values.clone(),
                                    ))
                                }
                            },
                            translated,
                            GlobalTermId::index,
                        )
                    }),
            );
        }
        SelectedRows::Second(
            self.resident(origin)
                .into_iter()
                .filter(move |source| {
                    self.operation.ready().is_ok()
                        && match stream {
                            Stream::Ordinary => source.quad_count() != 0,
                            Stream::Reifier => source.reifiers().next().is_some(),
                            Stream::Annotation => source.annotations().next().is_some(),
                        }
                })
                .flat_map(move |source| {
                    let translated = self.translate_pattern(source, origin, pattern);
                    self.rows_from(
                        origin,
                        move |pattern| {
                            let dataset = source;
                            let ordered = match (origin, stream, pattern.s) {
                                (SegmentedStackSource::Head, Stream::Reifier, None)
                                    if pattern.o.is_some() =>
                                {
                                    Some(StatisticsStream::Reifiers)
                                }
                                (SegmentedStackSource::Head, Stream::Annotation, None)
                                    if pattern.p.is_some() || pattern.o.is_some() =>
                                {
                                    Some(StatisticsStream::Annotations)
                                }
                                _ => None,
                            };
                            if let Some(stream) = ordered {
                                let indexed = dataset.native_ordered_subject_quads(
                                    stream, None, None, pattern.p, pattern.o, pattern.g,
                                );
                                if indexed.is_none() {
                                    let _: Result<(), _> = self.operation.fail(
                                        SegmentedError::Corrupt("resident statement order missing"),
                                    );
                                }
                                return SelectedRows::First(indexed.into_iter().flatten());
                            }
                            let matches = move |row: &QuadIds| {
                                pattern.s.is_none_or(|id| row.s == id)
                                    && pattern.p.is_none_or(|id| row.p == id)
                                    && pattern.o.is_none_or(|id| row.o == id)
                                    && pattern.g.matches(row.g)
                            };
                            SelectedRows::Second(
                                (stream == Stream::Ordinary)
                                    .then_some(())
                                    .into_iter()
                                    .flat_map(move |()| {
                                        dataset.quads_for_pattern(
                                            pattern.s, pattern.p, pattern.o, pattern.g,
                                        )
                                    })
                                    .chain(
                                        (stream == Stream::Reifier)
                                            .then_some(())
                                            .into_iter()
                                            .flat_map(move |()| {
                                                pattern
                                                    .s
                                                    .into_iter()
                                                    .flat_map(move |subject| {
                                                        dataset.reifier_quads_of(subject)
                                                    })
                                                    .chain(
                                                        pattern
                                                            .s
                                                            .is_none()
                                                            .then_some(())
                                                            .into_iter()
                                                            .flat_map(move |()| {
                                                                dataset.reifier_quads_in_graph(
                                                                    pattern.g,
                                                                )
                                                            }),
                                                    )
                                                    .filter(matches)
                                            }),
                                    )
                                    .chain(
                                        (stream == Stream::Annotation)
                                            .then_some(())
                                            .into_iter()
                                            .flat_map(move |()| {
                                                pattern
                                                    .s
                                                    .into_iter()
                                                    .flat_map(move |subject| {
                                                        dataset
                                                            .annotations_of_with_graph(subject)
                                                            .map(move |(p, o, g)| QuadIds {
                                                                s: subject,
                                                                p,
                                                                o,
                                                                g,
                                                            })
                                                    })
                                                    .chain(
                                                        pattern
                                                            .s
                                                            .is_none()
                                                            .then_some(())
                                                            .into_iter()
                                                            .flat_map(move |()| {
                                                                dataset.annotation_quads_in_graph(
                                                                    pattern.g,
                                                                )
                                                            }),
                                                    )
                                                    .filter(matches)
                                            }),
                                    ),
                            )
                        },
                        translated,
                        local_index,
                    )
                }),
        )
    }

    /// The removal rows matching `pattern`, read from the resident removal
    /// carriers. The first source has nothing earlier to remove.
    fn removed_rows(&self, pattern: ProbePattern<GlobalTermId>) -> u64 {
        (1..self.source_count())
            .map(|layer| {
                let origin = if layer == self.sessions.len() {
                    SegmentedStackSource::HeadRemovals
                } else {
                    SegmentedStackSource::Removals(layer)
                };
                let Some(removals) = self.resident(origin) else {
                    return 0;
                };
                let Some(local) = self
                    .translate_pattern(removals, origin, pattern)
                    .or_else(|error| self.operation.fail(error))
                    .ok()
                    .flatten()
                else {
                    return 0;
                };
                let matches = |row: &QuadIds| {
                    local.p.is_none_or(|id| row.p == id)
                        && local.o.is_none_or(|id| row.o == id)
                        && local.g.matches(row.g)
                };
                // With no graph to filter by, the index run is exactly the rows.
                let quads = if local.g == GraphMatch::Any {
                    removals.cardinality_estimate(None, local.p, local.o, local.g)
                } else {
                    removals
                        .quads_for_pattern(None, local.p, local.o, local.g)
                        .count()
                };
                let statements = removals
                    .reifier_quads_in_graph(local.g)
                    .chain(removals.annotation_quads_in_graph(local.g))
                    .filter(matches)
                    .count();
                (quads + statements) as u64
            })
            .fold(0, u64::saturating_add)
    }

    /// The first source after `layer`, up to `prefix`, whose removals hold `row`.
    fn first_removal(
        &self,
        layer: usize,
        row: QuadIds<GlobalTermId>,
        prefix: usize,
    ) -> Option<usize> {
        let pattern = ProbePattern {
            s: Some(row.s),
            p: Some(row.p),
            o: Some(row.o),
            g: row.g.map_or(GraphMatch::Default, GraphMatch::Named),
        };
        (layer + 1..=prefix).find(|&newer| {
            let origin = if newer == self.sessions.len() {
                SegmentedStackSource::HeadRemovals
            } else {
                SegmentedStackSource::Removals(newer)
            };
            [Stream::Ordinary, Stream::Reifier, Stream::Annotation]
                .into_iter()
                .any(|stream| self.physical_rows(origin, stream, pattern).next().is_some())
        })
    }

    fn visible_at(&self, layer: usize, row: QuadIds<GlobalTermId>, prefix: usize) -> bool {
        layer <= prefix && self.first_removal(layer, row, prefix).is_none()
    }

    fn shadowed_by_ordinary(
        &self,
        layer: usize,
        row: QuadIds<GlobalTermId>,
        prefix: usize,
    ) -> bool {
        let pattern = ProbePattern {
            s: Some(row.s),
            p: Some(row.p),
            o: Some(row.o),
            g: row.g.map_or(GraphMatch::Default, GraphMatch::Named),
        };
        (layer + 1..=prefix).any(|newer| {
            self.physical_rows(self.source_at(newer), Stream::Ordinary, pattern)
                .next()
                .is_some()
        })
    }

    /// Whether an annotation of `reifier` in `graph`, held by source `layer`, reads
    /// as an ordinary quad: a declaration applied as of `layer` and none applies in
    /// the whole stack.
    ///
    /// The first row of a reifier in a graph probes the reifier streams from the
    /// oldest source until a surviving declaration, so in the worst case all of
    /// them. The memo then answers for every layer, while it has room for the check
    /// and, past `LAPSED_SPANS` spans, the list of `Lapsed` had room too. Otherwise
    /// the next row probes again.
    fn declaration_lapsed(
        &self,
        layer: usize,
        reifier: GlobalTermId,
        graph: Option<GlobalTermId>,
    ) -> Result<bool, SegmentedError> {
        if let Some(lapsed) = self
            .operation
            .with_memo(|memo| Ok(memo.declaration_lapsed(self.view, reifier, graph, layer)))?
        {
            return Ok(lapsed);
        }
        let pattern = ProbePattern {
            s: Some(reifier),
            p: None,
            o: None,
            g: graph.map_or(GraphMatch::Default, GraphMatch::Named),
        };
        let end = self.source_count().saturating_sub(1);
        let mut lapsed = Lapsed::default();
        let mut applied = false;
        let mut applies = false;
        'sources: for source in 0..=end {
            #[cfg(test)]
            self.operation.with_memo(|memo| {
                memo.work.1 += 1;
                Ok(())
            })?;
            for row in self.physical_rows(self.source_at(source), Stream::Reifier, pattern) {
                let Some(removed) = self.first_removal(source, row, end) else {
                    applies = true;
                    break 'sources;
                };
                applied |= (source..removed).contains(&layer);
                lapsed.push(source..removed, &self.operation)?;
            }
        }
        // A failed probe ends its rows early. Nothing found before it is an answer.
        self.operation.ready()?;
        let remember = |spans| {
            self.operation
                .with_memo(|memo| memo.remember_declaration(self.view, reifier, graph, spans))
        };
        if applies {
            // No span is needed, so the memo can have the list's bytes.
            drop(lapsed);
            remember(None)?;
        } else if let Some(spans) = lapsed.spans() {
            // The list holds the only copy of its spans, so it stays until the memo
            // has them, and goes when this check returns.
            remember(Some(spans))?;
        }
        Ok(applied && !applies)
    }

    fn logical_rows(
        &self,
        kind: StatementKind,
        pattern: ProbePattern<GlobalTermId>,
    ) -> impl Iterator<Item = QuadIds<GlobalTermId>> + '_ {
        self.logical_rows_to(Some(kind), pattern, self.source_count())
    }

    fn logical_rows_to(
        &self,
        kind: Option<StatementKind>,
        pattern: ProbePattern<GlobalTermId>,
        sources: usize,
    ) -> impl Iterator<Item = QuadIds<GlobalTermId>> + '_ {
        self.logical_rows_to_range(
            kind,
            pattern,
            sources,
            None::<crate::AnnotationValueRange<'_>>,
        )
    }

    fn logical_rows_to_range<'a, R: crate::AnnotationRangeSource + 'a>(
        &'a self,
        kind: Option<StatementKind>,
        pattern: ProbePattern<GlobalTermId>,
        sources: usize,
        values: Option<R>,
    ) -> impl Iterator<Item = QuadIds<GlobalTermId>> + 'a {
        debug_assert!(kind.is_none() || sources == self.source_count());
        let mut seen = Seen::new(&self.operation);
        let end = sources.saturating_sub(1);
        let indexed_annotations = kind == Some(StatementKind::Annotation)
            && pattern.s.is_none()
            && (pattern.p.is_some() || pattern.o.is_some())
            && values.is_none()
            && self.statement_indexes().annotation_values;
        (0..sources)
            .rev()
            .flat_map(move |layer| {
                let values = values.clone();
                [Stream::Annotation, Stream::Ordinary]
                    .into_iter()
                    .filter(move |stream| !indexed_annotations || *stream != Stream::Ordinary)
                    .flat_map(move |stream| {
                        self.physical_rows_range(
                            self.source_at(layer),
                            stream,
                            pattern,
                            values.clone(),
                        )
                        .map(move |row| (layer, stream, row))
                    })
            })
            .filter_map(move |(layer, stream, row)| {
                let mut select = || {
                    self.operation.ready()?;
                    if !self.visible_at(layer, row, end) {
                        return Ok(None);
                    }
                    let seen = seen.as_mut().map_err(|error| error.clone())?;
                    if !seen.insert(row)? {
                        return Ok(None);
                    }
                    // Same-layer annotations win. After visibility, any
                    // exact ordinary duplicate in a newer layer still shadows
                    // this row: a later removal of it would remove this row too.
                    if indexed_annotations && self.shadowed_by_ordinary(layer, row, end) {
                        return Ok(None);
                    }
                    let Some(kind) = kind else {
                        return Ok(Some(row));
                    };
                    self.operation.ready()?;
                    let actual = if stream == Stream::Ordinary {
                        StatementKind::Ordinary
                    } else {
                        let lapsed = self.declaration_lapsed(layer, row.s, row.g)?;
                        classify_statement(StatementKind::Annotation, false, lapsed, !lapsed)
                    };
                    Ok((actual == kind).then_some(row))
                };
                select()
                    .or_else(|error| self.operation.fail(error))
                    .ok()
                    .flatten()
            })
    }

    fn reifiers(
        &self,
        pattern: ProbePattern<GlobalTermId>,
    ) -> impl Iterator<Item = QuadIds<GlobalTermId>> + '_ {
        self.reifiers_to(pattern, self.source_count())
    }

    fn physical_reifier_components(
        &self,
        origin: SegmentedStackSource,
        components: [Option<GlobalTermId>; 3],
        graph: GraphMatch<GlobalTermId>,
    ) -> impl Iterator<Item = QuadIds<GlobalTermId>> + '_ {
        let pattern = ProbePattern {
            s: None,
            p: None,
            o: None,
            g: graph,
        };
        let bounded = components.iter().any(Option::is_some);
        let sealed = match origin {
            SegmentedStackSource::Layer(index) if bounded => self
                .sessions
                .get(index)
                .filter(|source| source.has_statement_postings()),
            _ => None,
        };
        let head = (bounded && origin == SegmentedStackSource::Head)
            .then(|| self.resident(origin))
            .flatten();
        let scan = (sealed.is_none() && head.is_none()).then_some(());
        scan.into_iter()
            .flat_map(move |()| self.physical_rows(origin, Stream::Reifier, pattern))
            .chain(
                sealed
                    .into_iter()
                    .filter(move |source| {
                        self.operation.ready().is_ok()
                            && source.has_stream_rows(Stream::Reifier as usize)
                    })
                    .flat_map(move |source| {
                        let translated = translate_structural(pattern, components, |id| {
                            self.translate_term(source, origin, id)
                        });
                        self.rows_from(
                            origin,
                            move |(graph, components)| {
                                Key::components(components)
                                    .and_then(|key| source.indexed_statement_rows(key, graph))
                                    .into_iter()
                                    .flatten()
                            },
                            translated,
                            GlobalTermId::index,
                        )
                    }),
            )
            .chain(
                head.into_iter()
                    .filter(move |source| {
                        self.operation.ready().is_ok() && source.reifiers().next().is_some()
                    })
                    .flat_map(move |source| {
                        let translated = translate_structural(pattern, components, |id| {
                            self.translate_term(source, origin, id)
                        });
                        self.rows_from(
                            origin,
                            move |(graph, components)| {
                                source
                                    .try_reifier_quads_for_components(components, graph)
                                    .or_else(|error| self.operation.fail(error.into()))
                                    .ok()
                                    .into_iter()
                                    .flatten()
                            },
                            translated,
                            local_index,
                        )
                    }),
            )
    }

    fn reifiers_to(
        &self,
        pattern: ProbePattern<GlobalTermId>,
        sources: usize,
    ) -> impl Iterator<Item = QuadIds<GlobalTermId>> + '_ {
        self.merge_reifier_layers(sources, move |origin| {
            self.physical_rows(origin, Stream::Reifier, pattern)
        })
    }

    fn merge_reifier_layers<'a, R: Iterator<Item = QuadIds<GlobalTermId>> + 'a>(
        &'a self,
        sources: usize,
        rows: impl Fn(SegmentedStackSource) -> R + 'a,
    ) -> impl Iterator<Item = QuadIds<GlobalTermId>> + 'a {
        // Each source stores each reifier binding once. Its unique RDF term
        // identities remain distinct after translation into the query's IDs.
        // Only overlapping sources can repeat a complete binding.
        let mut seen = (sources > 1).then(|| Seen::new(&self.operation));
        let end = sources.saturating_sub(1);
        (0..sources)
            .rev()
            .flat_map(move |layer| rows(self.source_at(layer)).map(move |row| (layer, row)))
            .filter_map(move |(layer, row)| {
                let mut select = || {
                    self.operation.ready()?;
                    if !self.visible_at(layer, row, end) {
                        return Ok(None);
                    }
                    self.operation.ready()?;
                    let novel = match &mut seen {
                        Some(seen) => seen.as_mut().map_err(|error| error.clone())?.insert(row)?,
                        None => true,
                    };
                    Ok(novel.then_some(row))
                };
                select()
                    .or_else(|error| self.operation.fail(error))
                    .ok()
                    .flatten()
            })
    }

    pub(super) fn source_rows(
        &self,
        family: crate::source::SourceFamily,
        pattern: ProbePattern<GlobalTermId>,
        sources: usize,
    ) -> impl Iterator<Item = QuadIds<GlobalTermId>> + '_ {
        use crate::source::SourceFamily;
        (family == SourceFamily::Statements)
            .then_some(())
            .into_iter()
            .flat_map(move |()| self.logical_rows_to(None, pattern, sources))
            .chain(
                (family == SourceFamily::Reifiers)
                    .then_some(())
                    .into_iter()
                    .flat_map(move |()| self.reifiers_to(pattern, sources)),
            )
    }

    pub(super) fn physical_source_rows(
        &self,
        origin: SegmentedStackSource,
    ) -> impl Iterator<Item = QuadIds<GlobalTermId>> + '_ {
        [Stream::Ordinary, Stream::Reifier, Stream::Annotation]
            .into_iter()
            .flat_map(move |stream| {
                self.physical_rows(
                    origin,
                    stream,
                    ProbePattern {
                        s: None,
                        p: None,
                        o: None,
                        g: GraphMatch::Any,
                    },
                )
            })
    }
}

impl SegmentedStackQuery<'_> {
    fn declaration_source(&self, layer: usize) -> SegmentedStackSource {
        if layer == self.sessions.len() {
            SegmentedStackSource::HeadDeclarations
        } else {
            SegmentedStackSource::Declarations(layer)
        }
    }

    fn declared_graphs(&self) -> impl Iterator<Item = GlobalTermId> + '_ {
        (0..self.source_count()).flat_map(move |layer| {
            let origin = self.declaration_source(layer);
            self.resident(origin).into_iter().flat_map(move |source| {
                source
                    .named_graphs()
                    .map_while(move |id| self.intern_source_term(origin, local_index(id)).ok())
            })
        })
    }
}

impl SegmentedStackQuery<'_> {
    pub(crate) fn annotation_quads_for_range_owned<'a, R: crate::AnnotationRangeSource + 'a>(
        &'a self,
        predicate: Option<GlobalTermId>,
        object: Option<GlobalTermId>,
        graph: GraphMatch<GlobalTermId>,
        range: R,
    ) -> impl Iterator<Item = QuadIds<GlobalTermId>> + Send + 'a {
        self.logical_rows_to_range(
            Some(StatementKind::Annotation),
            ProbePattern {
                s: None,
                p: predicate,
                o: object,
                g: graph,
            },
            self.source_count(),
            Some(range),
        )
    }
}

/// The stack snapshot's identity, computed on each request from its layers.
impl crate::ContentIdentified for SegmentedStackQuery<'_> {
    type IdentityError = SegmentedError;

    fn content_identity(&self) -> Result<purrdf_hash::hex::Digest32, Self::IdentityError> {
        self.check_ready()?;
        Ok(self.snapshot.content_identity()?)
    }
}

impl DatasetView for SegmentedStackQuery<'_> {
    type Id = GlobalTermId;
    type ReadError = SegmentedError;

    fn with_cursor_reads<U: crate::CursorReads<Self>>(user: U) -> Option<U::Output> {
        Some(user.with_cursor())
    }

    fn visit_read_error<'error>(
        error: &'error Self::ReadError,
        visitor: &mut dyn thin_rust_error::ErrorVisitor<'error>,
    ) {
        thin_rust_error::StructuredError::visit(error, visitor);
    }
    type TermGuard<'a>
        = SegmentedStackTermGuard<'a>
    where
        Self: 'a;
    type ProbePlan = ();

    fn source_version(&self) -> Result<Option<crate::source::SourceVersion>, Self::ReadError> {
        self.capture_source_version()
            .map(Some)
            .or_else(|error| self.operation.fail(error))
    }

    fn visit_source_changes<B>(
        &self,
        previous: &crate::source::SourceVersion,
        visit: impl FnMut(
            crate::source::SourceSide,
            crate::source::SourceFamily,
            crate::source::SourceRowRef<'_>,
        ) -> std::ops::ControlFlow<B>,
    ) -> Result<crate::source::SourceVisit<B>, Self::ReadError> {
        self.observed_source_changes(previous, visit)
            .or_else(|error| self.operation.fail(error))
    }

    fn statistics(&self) -> Option<&dyn crate::SnapshotStatistics<Self::Id>> {
        self.check_ready().ok().map(|()| self as _)
    }

    fn read_error(&self) -> Option<Self::ReadError> {
        self.check_ready().err()
    }

    fn storage_live_budget(&self) -> Option<u64> {
        Some(self.operation.live_limit())
    }

    fn max_owned_term_bytes(&self) -> Option<u64> {
        let bound = self.sessions.iter().try_fold(0, |widest: u64, session| {
            session
                .max_owned_term_bytes()
                .map(|bound| widest.max(bound))
        })?;
        let bound = self.snapshot.layers.iter().fold(bound, |widest, layer| {
            widest.max(layer.metadata.max_owned_term_bytes())
        });
        Some(
            self.snapshot
                .head
                .as_ref()
                .map_or(bound, |head| bound.max(head.max_owned_term_bytes)),
        )
    }

    fn triple_term_nesting_bound(&self) -> Option<usize> {
        let metadata = self
            .snapshot
            .layers
            .iter()
            .map(|layer| &layer.metadata)
            .chain(self.snapshot.head.iter().map(|head| &head.metadata));
        let resident_bounds = metadata
            .flat_map(|metadata| {
                metadata
                    .removals()
                    .into_iter()
                    .chain(metadata.declarations())
            })
            .map(DatasetView::triple_term_nesting_bound)
            .chain(
                self.snapshot
                    .head
                    .iter()
                    .map(|head| head.dataset.triple_term_nesting_bound()),
            );
        crate::dataset_view::widest_nesting_bound(
            self.sessions
                .iter()
                .map(DatasetView::triple_term_nesting_bound)
                .chain(resident_bounds),
        )
    }

    fn reserve_owned_workspace(
        &self,
        bytes: u64,
    ) -> Option<Result<crate::OwnedWorkspaceReservation<Self::ReadError>, Self::ReadError>> {
        Some(self.operation.reserve_owned_workspace(bytes))
    }

    fn reserve_workspace(
        &self,
        bytes: u64,
    ) -> Result<impl WorkspaceReservation<Error = Self::ReadError> + '_, Self::ReadError> {
        self.operation.reserve_workspace(bytes)
    }

    fn resolve(&self, id: Self::Id) -> Result<Self::TermGuard<'_>, Self::ReadError> {
        let resolve = || {
            self.operation.ready()?;
            let term = {
                let ids = lock_read_state(&self.identities);
                usize::try_from(id.index())
                    .ok()
                    .and_then(|index| ids.representatives.get(index))
                    .map(|entry| entry.term)
            }
            .ok_or(SegmentedError::Corrupt("foreign query term ID"))?;
            let source = match term.source {
                SegmentedStackSource::Layer(index) => {
                    SourceGuard::Sealed(self.sessions[index].resolve(
                        GlobalTermId::from_index(term.index).map_err(StorageError::from)?,
                    )?)
                }
                other => {
                    let dataset = self
                        .resident(other)
                        .ok_or(SegmentedError::Corrupt("missing resident source"))?;
                    let local = TermId::from_index(
                        u32::try_from(term.index).map_err(|_| SegmentedError::AddressExhausted)?,
                    )
                    .map_err(StorageError::from)?;
                    SourceGuard::Resident(dataset.resolve(local))
                }
            };
            let mut children = [id; 3];
            let mut position = 0;
            let mut failure = None;
            source.term().map_ids(|index| {
                if failure.is_none() {
                    match self.intern_source_term(term.source, index) {
                        Ok(child) => children[position] = child,
                        Err(error) => failure = Some(error),
                    }
                }
                position += 1;
            });
            if let Some(error) = failure {
                return Err(error);
            }
            Ok(SegmentedStackTermGuard { source, children })
        };
        resolve().or_else(|error| self.operation.fail(error))
    }

    fn term_id_by_value(&self, value: &TermValue) -> Result<Option<Self::Id>, Self::ReadError> {
        let lookup = || {
            self.operation.ready()?;
            if let Some(id) = self.find_touched(value)? {
                return Ok(Some(id));
            }
            for (index, source) in self.sessions.iter().enumerate() {
                if let Some(id) = source.term_id_by_value(value)? {
                    return self
                        .intern_source_term(SegmentedStackSource::Layer(index), id.index())
                        .map(Some);
                }
            }
            if let Some(head) = self.resident(SegmentedStackSource::Head)
                && let Some(id) = head.term_id_by_value(value)
            {
                return self
                    .intern_source_term(SegmentedStackSource::Head, local_index(id))
                    .map(Some);
            }
            for layer in 0..self.source_count() {
                let origin = self.declaration_source(layer);
                if let Some(source) = self.resident(origin)
                    && let Some(id) = source.term_id_by_value(value)
                {
                    return self.intern_source_term(origin, local_index(id)).map(Some);
                }
            }
            Ok(None)
        };
        lookup().or_else(|error| self.operation.fail(error))
    }

    fn capabilities(&self) -> RdfStoreCapabilities {
        let mut caps = self
            .sessions
            .iter()
            .fold(RdfStoreCapabilities::plain_rdf(), |caps, source| {
                caps.union(source.capabilities())
            });
        if let Some(head) = self.resident(SegmentedStackSource::Head) {
            caps = caps.union(head.capabilities());
        }
        caps.annotations |= caps.reifiers;
        caps.named_graphs |= (0..self.source_count()).any(|layer| {
            self.resident(self.declaration_source(layer))
                .is_some_and(|source| source.named_graphs().next().is_some())
        });
        caps
    }

    fn term_count(&self) -> u64 {
        self.touched_terms() as u64
    }

    fn quads(&self) -> impl Iterator<Item = QuadIds<Self::Id>> + '_ {
        self.quads_for_pattern(None, None, None, GraphMatch::Any)
    }

    /// A lookup is answered by an index or prunes storage units.
    fn lookup_reads_every_quad(&self) -> bool {
        false
    }

    fn quads_for_pattern(
        &self,
        s: Option<Self::Id>,
        p: Option<Self::Id>,
        o: Option<Self::Id>,
        g: GraphMatch<Self::Id>,
    ) -> impl Iterator<Item = QuadIds<Self::Id>> + '_ {
        self.logical_rows(StatementKind::Ordinary, ProbePattern { s, p, o, g })
    }

    fn probe_plan(&self, _: bool, _: bool, _: bool, _: GraphMatch<Self::Id>) {}

    /// Upper bound on the rows of `quads_for_pattern`.
    ///
    /// On a stack of one source, an unbound-subject pattern with an `Exact`
    /// statistic returns it and reads no row block; it includes the reifier and
    /// annotation rows of the pattern, which the scan does not yield. Every
    /// other pattern is counted row by row and is exact: any pattern on a
    /// layered stack, a bound subject, a pair no source keeps a frequency for,
    /// and an object under an unbound predicate.
    fn cardinality_estimate(
        &self,
        s: Option<Self::Id>,
        p: Option<Self::Id>,
        o: Option<Self::Id>,
        g: GraphMatch<Self::Id>,
    ) -> u64 {
        if self.source_count() == 1
            && s.is_none()
            && let Some(count) =
                crate::SnapshotStatistics::pattern(self, ProbePattern { s, p, o, g })
            && count.accuracy == StatisticsAccuracy::Exact
        {
            return count.value;
        }
        self.quads_for_pattern(s, p, o, g)
            .fold(0_u64, |count, _| count.saturating_add(1))
    }

    /// With an unbound subject, where every source keeps a statistic for the
    /// pattern: the sum of those figures less the matching removal rows held in
    /// memory, and no less than zero, so that no row is read. It counts
    /// shadowed rows and reifier and annotation rows, and counts a row that
    /// several layers repeat once per layer; a removal of an absent row still
    /// subtracts. It is a ranking figure and a bound in neither direction. A
    /// plan under a ceiling does not use it. A bound
    /// subject, a pattern without a statistic, and an object under an unbound
    /// predicate, which the statistics do not narrow by, are counted as by
    /// `cardinality_estimate`.
    fn ranking_estimate(
        &self,
        s: Option<Self::Id>,
        p: Option<Self::Id>,
        o: Option<Self::Id>,
        g: GraphMatch<Self::Id>,
    ) -> u64 {
        let pattern = ProbePattern { s, p, o, g };
        if s.is_none()
            && (p.is_some() || o.is_none())
            && let Some(count) = crate::SnapshotStatistics::pattern(self, pattern)
        {
            return count.value.saturating_sub(self.removed_rows(pattern));
        }
        self.cardinality_estimate(s, p, o, g)
    }

    fn ranking_cost(&self, pattern: ProbePattern<Self::Id>, (): &()) -> crate::AccessCost {
        crate::AccessCost::from_cardinality(
            self.ranking_estimate(pattern.s, pattern.p, pattern.o, pattern.g),
        )
    }

    /// With one source, its dictionary size. Term identifiers are assigned as
    /// terms are read, so `term_count` follows the query's history.
    fn join_domain_size(&self) -> u64 {
        let touched = self.touched_terms() as u64;
        if self.source_count() != 1 {
            return touched;
        }
        let dictionary = self.sessions.first().map_or_else(
            || {
                self.resident(SegmentedStackSource::Head)
                    .map_or(0, |head| head.term_count() as u64)
            },
            DatasetView::term_count,
        );
        touched.max(dictionary)
    }

    fn quads_for_pattern_with_plan(
        &self,
        (): &(),
        s: Option<Self::Id>,
        p: Option<Self::Id>,
        o: Option<Self::Id>,
        g: GraphMatch<Self::Id>,
    ) -> impl Iterator<Item = QuadIds<Self::Id>> + '_ {
        self.quads_for_pattern(s, p, o, g)
    }

    fn reifier_quads(&self) -> impl Iterator<Item = QuadIds<Self::Id>> + '_ {
        self.reifier_quads_in_graph(GraphMatch::Any)
    }

    fn reifier_quads_of(&self, reifier: Self::Id) -> impl Iterator<Item = QuadIds<Self::Id>> + '_ {
        self.reifiers(ProbePattern {
            s: Some(reifier),
            p: None,
            o: None,
            g: GraphMatch::Any,
        })
    }

    fn reifier_quads_in_graph(
        &self,
        g: GraphMatch<Self::Id>,
    ) -> impl Iterator<Item = QuadIds<Self::Id>> + '_ {
        self.reifiers(ProbePattern {
            s: None,
            p: None,
            o: None,
            g,
        })
    }

    fn reifier_quads_for_target(
        &self,
        target: Self::Id,
        graph: GraphMatch<Self::Id>,
    ) -> impl Iterator<Item = QuadIds<Self::Id>> + '_ {
        self.reifiers(ProbePattern {
            s: None,
            p: None,
            o: Some(target),
            g: graph,
        })
    }

    fn statement_indexes(&self) -> StatementIndexSupport {
        let indexed = |stream: Stream| {
            self.sessions.iter().all(|source| {
                source.has_statement_postings() || !source.has_stream_rows(stream as usize)
            })
        };
        let reifiers = indexed(Stream::Reifier);
        StatementIndexSupport {
            reifier_targets: reifiers,
            reifier_components: reifiers,
            annotation_values: indexed(Stream::Annotation),
        }
    }

    fn statement_cardinality_estimate(
        &self,
        _pattern: ProbePattern<Self::Id>,
        _components: [Option<Self::Id>; 3],
    ) -> Option<u64> {
        // Optional planning refinements must not spend the request grant.
        // The authenticated headers are already open, and the resident
        // population needs neither term translation nor a provider read.
        self.operation.ready().ok()?;
        let support = self.statement_indexes();
        if !support.reifier_targets || !support.annotation_values {
            return None;
        }
        let sealed = self.sessions.iter().try_fold(0_u64, |count, layer| {
            count
                .checked_add(layer.stream_row_count(Stream::Reifier as usize))?
                .checked_add(layer.stream_row_count(Stream::Annotation as usize))
        })?;
        let head = match self.resident(SegmentedStackSource::Head) {
            Some(head) => head.statement_cardinality_estimate(
                ProbePattern {
                    s: None,
                    p: None,
                    o: None,
                    g: GraphMatch::Any,
                },
                [None; 3],
            )?,
            None => 0,
        };
        sealed.checked_add(head)
    }

    fn reifier_quads_for_components(
        &self,
        components: [Option<Self::Id>; 3],
        graph: GraphMatch<Self::Id>,
    ) -> impl Iterator<Item = QuadIds<Self::Id>> + '_ {
        self.merge_reifier_layers(self.source_count(), move |origin| {
            self.physical_reifier_components(origin, components, graph)
        })
    }

    fn annotation_quads(&self) -> impl Iterator<Item = QuadIds<Self::Id>> + '_ {
        self.annotation_quads_in_graph(GraphMatch::Any)
    }

    fn annotations_of_with_graph(
        &self,
        reifier: Self::Id,
    ) -> impl Iterator<Item = (Self::Id, Self::Id, Option<Self::Id>)> + '_ {
        self.logical_rows(
            StatementKind::Annotation,
            ProbePattern {
                s: Some(reifier),
                p: None,
                o: None,
                g: GraphMatch::Any,
            },
        )
        .map(|row| (row.p, row.o, row.g))
    }

    fn annotation_quads_in_graph(
        &self,
        g: GraphMatch<Self::Id>,
    ) -> impl Iterator<Item = QuadIds<Self::Id>> + '_ {
        self.logical_rows(
            StatementKind::Annotation,
            ProbePattern {
                s: None,
                p: None,
                o: None,
                g,
            },
        )
    }

    fn annotation_quads_for_pattern(
        &self,
        predicate: Option<Self::Id>,
        object: Option<Self::Id>,
        graph: GraphMatch<Self::Id>,
    ) -> impl Iterator<Item = QuadIds<Self::Id>> + '_ {
        self.logical_rows(
            StatementKind::Annotation,
            ProbePattern {
                s: None,
                p: predicate,
                o: object,
                g: graph,
            },
        )
    }

    fn annotation_quads_for_range<'a>(
        &'a self,
        predicate: Option<Self::Id>,
        object: Option<Self::Id>,
        graph: GraphMatch<Self::Id>,
        range: &'a crate::AnnotationValueRange<'a>,
    ) -> impl Iterator<Item = QuadIds<Self::Id>> + 'a {
        self.annotation_quads_for_range_owned(predicate, object, graph, range)
    }

    fn named_graphs(&self) -> impl Iterator<Item = Self::Id> + '_ {
        let mut seen = Seen::new(&self.operation);
        self.declared_graphs()
            .chain(
                self.quads()
                    .chain(self.reifier_quads())
                    .chain(self.annotation_quads())
                    .filter_map(|row| row.g),
            )
            .filter_map(move |id| {
                let mut insert = || {
                    self.operation.ready()?;
                    Ok(seen
                        .as_mut()
                        .map_err(|error| error.clone())?
                        .insert(id)?
                        .then_some(id))
                };
                insert()
                    .or_else(|error| self.operation.fail(error))
                    .ok()
                    .flatten()
            })
    }
}

impl FallibleDatasetView for SegmentedStackQuery<'_> {
    type Error = SegmentedError;
    type Evidence = super::super::SegmentedEvidence<SegmentedStackSnapshot>;

    fn operation_status(&self) -> ViewOperationStatus<Self::Error, Self::Evidence> {
        let result = self.check_ready();
        let evidence = self.operation.evidence(self.snapshot.clone());
        match result {
            Ok(()) => ViewOperationStatus::Ready { evidence },
            Err(error) => ViewOperationStatus::Failed { error, evidence },
        }
    }
}
