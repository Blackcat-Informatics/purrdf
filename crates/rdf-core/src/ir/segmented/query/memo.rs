// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! What stack queries have learned about their pinned, immutable sources.
//!
//! One operation can read several views, as the change feed does. Term identifiers
//! and source indexes mean something in one view only, so every key names its view.
//!
//! Every entry can be derived again, so the memo is optional storage. It grows
//! only into spare live bytes, up to half of the caller's ceiling, and a read or
//! reservation that needs its bytes takes them back before any block is evicted.

use std::ops::Range;

use purrdf_lex::allocation::StorageError;

use super::{QueryStorage, SegmentedError, SegmentedReservation, SegmentedStackSource};
use crate::GlobalTermId;
use crate::WorkspaceReservation as _;
use crate::hash::table::HashTable;
use crate::hash::{hash_of, reserve_table_with_memory};

/// The part of the live-byte ceiling the memo may hold, as a divisor.
///
/// The memo never displaces a block, so the share only bounds what one query
/// retains. In the reads of `docs/benchmarks/segmented-removal-translation.md` a
/// half is the least share that loses nothing: the whole ceiling gives the same
/// request counts. A quarter starts over empty more often, so it repeats lookups
/// and refuses reads that a half answers.
const CEILING_SHARE: u64 = 2;

/// A growing buffer is replaced by one of at most twice its bytes, and both are
/// live during the copy, so growth stays within three times the retained bytes.
const GROWTH_FACTOR: u64 = 3;

/// A view among those that share one operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct ViewKey(u64);

/// What a completed lookup of a term in one source proved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Address {
    /// The term's zero-based local index.
    Local(u64),
    /// The source does not have the term.
    Absent,
}

#[derive(Debug)]
struct Translation {
    key: (ViewKey, SegmentedStackSource, GlobalTermId),
    address: Address,
}

/// Whether a reifier is declared in one graph.
#[derive(Debug)]
struct Declaration {
    key: (ViewKey, GlobalTermId, Option<GlobalTermId>),
    /// `None` while a declaration applies in the whole stack. Otherwise the
    /// entries of `StackMemo::lapsed` that say as of which sources one did.
    lapsed: Option<Range<usize>>,
}

/// Source indexes as of which a declaration applied: from the source that holds
/// it to the one before the source that removes it.
pub(super) type LapsedSpan = Range<usize>;

/// Whether the spans, ascending and disjoint, hold `source`.
pub(super) fn applied_at(spans: &[LapsedSpan], source: usize) -> bool {
    let next = spans.partition_point(|span| span.end <= source);
    spans.get(next).is_some_and(|span| span.start <= source)
}

/// The number of entries an insertion adds to each buffer.
#[derive(Clone, Copy, Default)]
struct Growth {
    translations: usize,
    declarations: usize,
    lapsed: usize,
}

#[derive(Debug)]
pub(in crate::ir::segmented) struct StackMemo {
    translations: HashTable<Translation>,
    declarations: HashTable<Declaration>,
    lapsed: Vec<LapsedSpan>,
    ceiling: u64,
    views: u64,
    /// Dictionary lookups by value and reifier-stream probes of declaration checks.
    #[cfg(test)]
    pub(super) work: (usize, usize),
    // Native buffers above die before their admission owner.
    storage: QueryStorage,
}

impl StackMemo {
    /// `reservation` must not reach the read cache: the memo grows while the
    /// cache is locked, and never by evicting a block.
    pub(in crate::ir::segmented) fn new(
        reservation: SegmentedReservation,
        live_limit: u64,
    ) -> Self {
        Self {
            translations: HashTable::new(),
            declarations: HashTable::new(),
            lapsed: Vec::new(),
            ceiling: live_limit / CEILING_SHARE,
            views: 0,
            #[cfg(test)]
            work: (0, 0),
            storage: QueryStorage {
                reservation,
                cause: None,
            },
        }
    }

    /// The key of a view opened now.
    pub(super) fn open_view(&mut self) -> Result<ViewKey, SegmentedError> {
        self.views = self
            .views
            .checked_add(1)
            .ok_or(SegmentedError::AddressExhausted)?;
        Ok(ViewKey(self.views))
    }

    /// The charged bytes of every buffer.
    pub(in crate::ir::segmented) const fn bytes(&self) -> u64 {
        self.storage.reservation.bytes()
    }

    /// Forget everything and return its bytes. False when there were none.
    pub(in crate::ir::segmented) fn release(&mut self) -> Result<bool, SegmentedError> {
        if self.bytes() == 0 {
            return Ok(false);
        }
        self.translations = HashTable::new();
        self.declarations = HashTable::new();
        self.lapsed = Vec::new();
        self.storage.reservation.resize(0)?;
        Ok(true)
    }

    /// The remembered result of a lookup, or `None` when unknown.
    pub(super) fn translation(
        &self,
        view: ViewKey,
        source: SegmentedStackSource,
        id: GlobalTermId,
    ) -> Option<Address> {
        let key = (view, source, id);
        self.translations
            .find(hash_of(&key), |entry| entry.key == key)
            .map(|entry| entry.address)
    }

    /// Remember a completed lookup if there is room.
    pub(super) fn remember_translation(
        &mut self,
        view: ViewKey,
        source: SegmentedStackSource,
        id: GlobalTermId,
        address: Address,
    ) -> Result<(), SegmentedError> {
        // Another reader of this query can have recorded the same lookup.
        if self.translation(view, source, id).is_none()
            && self.admit(Growth {
                translations: 1,
                ..Growth::default()
            })?
        {
            let key = (view, source, id);
            self.translations
                .insert_unique(hash_of(&key), Translation { key, address }, |entry| {
                    hash_of(&entry.key)
                });
        }
        Ok(())
    }

    /// Whether a declaration of `reifier` in `graph` applied as of `source` and
    /// none applies in the whole stack, or `None` when unknown.
    pub(super) fn declaration_lapsed(
        &self,
        view: ViewKey,
        reifier: GlobalTermId,
        graph: Option<GlobalTermId>,
        source: usize,
    ) -> Option<bool> {
        let key = (view, reifier, graph);
        self.declarations
            .find(hash_of(&key), |entry| entry.key == key)
            .map(|entry| {
                entry
                    .lapsed
                    .clone()
                    .is_some_and(|spans| applied_at(&self.lapsed[spans], source))
            })
    }

    /// Remember a completed declaration check if there is room. `lapsed` holds
    /// ascending disjoint spans in two parts, or is `None` while a declaration
    /// applies.
    pub(super) fn remember_declaration(
        &mut self,
        view: ViewKey,
        reifier: GlobalTermId,
        graph: Option<GlobalTermId>,
        lapsed: Option<[&[LapsedSpan]; 2]>,
    ) -> Result<(), SegmentedError> {
        let [first, rest] = lapsed.unwrap_or_default();
        let spans = first
            .len()
            .checked_add(rest.len())
            .ok_or(StorageError::SizeOverflow)?;
        if self.declaration_lapsed(view, reifier, graph, 0).is_none()
            && self.admit(Growth {
                declarations: 1,
                lapsed: spans,
                ..Growth::default()
            })?
        {
            let key = (view, reifier, graph);
            let start = self.lapsed.len();
            self.lapsed.extend_from_slice(first);
            self.lapsed.extend_from_slice(rest);
            let lapsed = lapsed.map(|_| start..self.lapsed.len());
            self.declarations
                .insert_unique(hash_of(&key), Declaration { key, lapsed }, |entry| {
                    hash_of(&entry.key)
                });
        }
        Ok(())
    }

    /// Admit room for `growth`. When the share or the spare live bytes are used
    /// up, start over empty, so that recent answers are the ones kept. False
    /// when not even that fits: the memo is then empty, and the caller goes on
    /// without remembering.
    ///
    /// An attempt that is refused can have charged some of its buffers. Those
    /// bytes are returned and give no reason to try again: there are at most two
    /// attempts, and the second one starts empty.
    fn admit(&mut self, growth: Growth) -> Result<bool, SegmentedError> {
        let held = self.bytes() != 0;
        if self.try_admit(growth)? {
            return Ok(true);
        }
        self.release()?;
        if held && self.try_admit(growth)? {
            return Ok(true);
        }
        self.release()?;
        Ok(false)
    }

    /// One attempt to admit room for `growth` beside what is held.
    ///
    /// Only a residency refusal is answered here, because it refuses nothing the
    /// query needs. Every other failure is returned.
    fn try_admit(&mut self, growth: Growth) -> Result<bool, SegmentedError> {
        let required =
            |held: usize, added: usize| held.checked_add(added).ok_or(StorageError::SizeOverflow);
        let translations = required(self.translations.len(), growth.translations)?;
        let declarations = required(self.declarations.len(), growth.declarations)?;
        let lapsed = required(self.lapsed.len(), growth.lapsed)?;
        if translations <= self.translations.capacity()
            && declarations <= self.declarations.capacity()
            && lapsed <= self.lapsed.capacity()
        {
            return Ok(true);
        }
        if self.bytes().saturating_mul(GROWTH_FACTOR) > self.ceiling {
            return Ok(false);
        }
        let admitted = self.storage.run(|memory| {
            reserve_table_with_memory(
                &mut self.translations,
                translations,
                |entry| hash_of(&entry.key),
                memory,
            )?;
            reserve_table_with_memory(
                &mut self.declarations,
                declarations,
                |entry| hash_of(&entry.key),
                memory,
            )?;
            let capacity = purrdf_lex::allocation::growth_capacity::<LapsedSpan>(
                self.lapsed.capacity(),
                lapsed,
            )?;
            memory.reserve(&mut self.lapsed, capacity)
        });
        match admitted {
            // First buffers have a least size, which a small share does not hold.
            Ok(()) => Ok(self.bytes() <= self.ceiling),
            Err(SegmentedError::Residency { .. }) => Ok(false),
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::super::view::{LAPSED_SPANS, Lapsed};
    use super::super::{SegmentedOperation, SegmentedStackQuery};
    use super::*;
    use crate::ir::segmented::{SegmentedBytes, SegmentedProvider, SegmentedSnapshot};
    use crate::term_fixture::iri;
    use crate::{
        DatasetView, QuadIds, RdfDatasetBuilder, SegmentedBuildLimits, SegmentedBuilder,
        SegmentedLayer, SegmentedLayerMetadata, SegmentedReadLimits, SegmentedResidentHead,
        SegmentedStack, SegmentedStackSnapshot, TermFactory, TermValue,
    };

    const REFUSAL: SegmentedError = SegmentedError::Provider {
        operation: "read stack source",
        host_code: Some(5),
    };

    #[derive(Debug)]
    struct Refusing {
        bytes: SegmentedBytes,
        enabled: Arc<AtomicBool>,
    }

    impl SegmentedProvider for Refusing {
        fn snapshot(&self) -> SegmentedSnapshot {
            self.bytes.snapshot()
        }
        fn byte_len(&self) -> u64 {
            self.bytes.byte_len()
        }
        fn read_at(&self, position: u64, output: &mut [u8]) -> Result<(), SegmentedError> {
            if self.enabled.load(Ordering::Relaxed) {
                return Err(REFUSAL);
            }
            self.bytes.read_at(position, output)
        }
    }

    const REIFIERS: usize = 6;
    const NOTES: usize = 5;

    fn limits(live_bytes: u64) -> SegmentedReadLimits {
        SegmentedReadLimits::new(live_bytes, 4, 1_000_000, 1 << 32, 4)
    }

    /// Four sealed layers that each remove one note of the layer before, and a
    /// head. The notes of a reifier are spread over all of them; the head or the
    /// oldest layer declares it.
    ///
    /// With `lapsed` spans, the oldest layer declares every reifier and the head
    /// removes every declaration. For more than one span the stack is deeper: every
    /// second source declares each reifier again and the one after it removes that.
    fn snapshot(enabled: &Arc<AtomicBool>, lapsed: usize) -> SegmentedStackSnapshot {
        let last = (2 * lapsed).saturating_sub(1).max(4);
        let note = |reifier: usize, note: usize| {
            [
                iri(&format!("reifier/{reifier}")),
                iri("note"),
                iri(&format!("object/{note}")),
            ]
        };
        let target = TermValue::Triple {
            s: iri("s").into(),
            p: iri("p").into(),
            o: iri("o").into(),
        };
        let mut stack = SegmentedStack::default();
        let mut layers = Vec::new();
        for source in 0..=last {
            let mut removals = RdfDatasetBuilder::new();
            if (1..=4).contains(&source) {
                let [s, p, o] =
                    note(source, source - 1).map(|value| removals.intern_value(&value).unwrap());
                removals.push_quad(s, p, o, None).unwrap();
            }
            if lapsed > 0 && (source == last || (source % 2 == 1 && source / 2 + 1 < lapsed)) {
                let p = removals
                    .intern_value(&TermValue::iri(purrdf_iri::vocab::rdf::REIFIES))
                    .unwrap();
                let o = removals.intern_value(&target).unwrap();
                for reifier in 0..REIFIERS {
                    let s = removals.intern_value(&note(reifier, 0)[0]).unwrap();
                    removals.push_quad(s, p, o, None).unwrap();
                }
            }
            let metadata =
                SegmentedLayerMetadata::new((source > 0).then(|| removals.freeze().unwrap()), None)
                    .unwrap();
            let declared = (0..REIFIERS).filter(|reifier| {
                if lapsed == 0 {
                    [0, last][reifier % 2] == source
                } else {
                    source % 2 == 0 && source / 2 < lapsed
                }
            });
            let notes = (0..REIFIERS).flat_map(|reifier| {
                (0..NOTES)
                    .filter(move |index| index % 5 == source)
                    .map(move |index| note(reifier, index))
            });
            if source == last {
                let mut head = RdfDatasetBuilder::new();
                for reifier in declared {
                    let s = head.intern_value(&note(reifier, 0)[0]).unwrap();
                    let o = head.intern_value(&target).unwrap();
                    head.push_reifier_in_graph(s, o, None).unwrap();
                }
                for row in notes {
                    let [s, p, o] = row.map(|value| head.intern_value(&value).unwrap());
                    head.push_annotation_in_graph(s, p, o, None).unwrap();
                }
                stack.set_head(Some(
                    SegmentedResidentHead::new(head.freeze().unwrap(), metadata).unwrap(),
                ));
                continue;
            }
            let mut builder = SegmentedBuilder::new(
                SegmentedBuildLimits::new(4096, 200_000, 4096, 512, 4).unwrap(),
            )
            .unwrap();
            let mut intern = |values: &[TermValue]| {
                let mut ids = Vec::new();
                builder.intern_batch(values, |_, id| ids.push(id)).unwrap();
                ids
            };
            let bindings: Vec<_> = declared
                .map(|reifier| intern(&[note(reifier, 0)[0].clone(), target.clone()]))
                .collect();
            let rows: Vec<_> = notes.map(|row| intern(&row)).collect();
            for ids in bindings {
                builder.push_reifier(ids[0], ids[1], None).unwrap();
            }
            for ids in rows {
                builder
                    .push_annotation(QuadIds {
                        s: ids[0],
                        p: ids[1],
                        o: ids[2],
                        g: None,
                    })
                    .unwrap();
            }
            let image = builder.seal().unwrap();
            let provider = Refusing {
                bytes: image.provider(),
                enabled: Arc::clone(enabled),
            };
            layers.push(Arc::new(
                SegmentedLayer::new(Arc::new(provider), image.receipt().clone(), metadata).unwrap(),
            ));
        }
        stack.publish(layers, limits(4_000_000)).unwrap();
        stack.snapshot().unwrap()
    }

    /// Every annotation of every reifier, as values in read order.
    fn annotations(
        query: &SegmentedStackQuery<'_>,
    ) -> Result<Vec<(usize, TermValue)>, SegmentedError> {
        let mut rows = Vec::new();
        for index in 0..REIFIERS {
            let Some(id) = query.term_id_by_value(&iri(&format!("reifier/{index}")))? else {
                continue;
            };
            let found: Vec<_> = query.annotations_of_with_graph(id).collect();
            query.check_ready()?;
            for (_, object, _) in found {
                rows.push((index, query.term_value(object)?.value().clone()));
            }
        }
        Ok(rows)
    }

    /// Every row: the annotations of every reifier, then the ordinary rows.
    fn every_row(
        query: &SegmentedStackQuery<'_>,
    ) -> Result<Vec<(usize, TermValue)>, SegmentedError> {
        let mut rows = annotations(query)?;
        let ordinary: Vec<_> = query.quads().collect();
        query.check_ready()?;
        for row in ordinary {
            rows.push((REIFIERS, query.term_value(row.o)?.value().clone()));
        }
        Ok(rows)
    }

    fn work(query: &SegmentedStackQuery<'_>) -> (usize, usize) {
        query.operation.with_memo(|memo| Ok(memo.work)).unwrap()
    }

    /// Lookups by value follow the distinct terms and sources, and declaration
    /// probes the distinct reifiers: reading the same rows again adds neither. The
    /// number of spans in which a declaration lapsed does not matter.
    #[test]
    fn lookups_and_probes_follow_distinct_keys_not_rows() {
        for lapsed in [0, 1, 9, 13] {
            let snapshot = snapshot(&Arc::default(), lapsed);
            let query = snapshot.query(limits(4_000_000)).unwrap();
            let rows = every_row(&query).unwrap();
            // Each removal takes the one note of its layer's predecessor.
            assert_eq!(rows.len(), REIFIERS * NOTES - 4);
            let (lookups, probes) = work(&query);
            let distinct = query
                .operation
                .with_memo(|memo| Ok(memo.translations.len()))
                .unwrap();
            assert_eq!(lookups, distinct, "one lookup for each term and source");
            assert!(
                probes <= REIFIERS * query.source_count(),
                "{probes} probes for {lapsed} spans"
            );
            assert_eq!(every_row(&query).unwrap(), rows);
            assert_eq!(work(&query), (lookups, probes));
        }
    }

    /// The smallest live-byte ceiling that completes the read has no room for the
    /// memo at its peak. The query answers the same rows and only repeats lookups;
    /// one byte less refuses what the read itself needs. So does a read whose
    /// declarations were all removed.
    #[test]
    fn a_ceiling_without_room_for_the_memo_keeps_every_row() {
        for lapsed in [0, 1] {
            let snapshot = snapshot(&Arc::default(), lapsed);
            let run = |live_bytes| {
                let query = snapshot.query(limits(live_bytes))?;
                Ok::<_, SegmentedError>((every_row(&query)?, every_row(&query)?, work(&query)))
            };
            let (rows, again, roomy) = run(4_000_000).unwrap();
            assert_eq!(rows, again);
            // Each removal takes one note. Every note a declaration applied to is
            // ordinary once that declaration is removed; the head's never had one.
            assert_eq!(rows.len(), REIFIERS * NOTES - 4);
            let ordinary = rows.iter().filter(|row| row.0 == REIFIERS).count();
            assert_eq!(ordinary, lapsed * (REIFIERS * (NOTES - 1) - 4));
            let (mut refused, mut admitted) = (0, 4_000_000);
            while admitted - refused > 1 {
                let middle = refused + (admitted - refused) / 2;
                if run(middle).is_ok() {
                    admitted = middle;
                } else {
                    refused = middle;
                }
            }
            let (first, second, tight) = run(admitted).unwrap();
            assert_eq!((&first, &second), (&rows, &rows));
            assert!(
                tight.0 > roomy.0,
                "the memo is given up: {tight:?} against {roomy:?}"
            );
            assert!(matches!(
                run(refused),
                Err(SegmentedError::Residency { .. } | SegmentedError::PinnedBlocks)
            ));
        }
    }

    /// A reservation that needs the memo's bytes takes them and evicts no block.
    #[test]
    fn the_memo_gives_way_before_a_cached_block() {
        let snapshot = snapshot(&Arc::default(), 0);
        let query = snapshot
            .query(SegmentedReadLimits::new(
                4_000_000,
                64,
                1_000_000,
                1 << 32,
                4,
            ))
            .unwrap();
        let rows = annotations(&query).unwrap();
        let remembered = query.operation.inspect_memo(StackMemo::bytes);
        assert_ne!(remembered, 0);
        let live = query.operation.evidence(()).live_bytes();
        let held = query
            .operation
            .reserve_workspace(4_000_000 - live + remembered)
            .unwrap();
        assert_eq!(query.operation.inspect_memo(StackMemo::bytes), 0);
        assert_eq!(query.operation.evidence(()).evictions(), 0);
        drop(held);
        assert_eq!(annotations(&query).unwrap(), rows);
    }

    /// A declaration that lapsed in more spans than a check holds inline needs a
    /// list, and then two buffers of the memo. With every number of spare live bytes
    /// the memo remembers every span, or nothing is kept and its bytes come back.
    #[test]
    fn a_partly_admitted_declaration_is_given_up() {
        // Buffer sizes are multiples of eight, so no window lies between two steps.
        const STEP: usize = 8;
        let base = match SegmentedOperation::new(limits(0)) {
            Err(SegmentedError::Residency { requested, .. }) => requested,
            other => panic!("no byte is admitted: {other:?}"),
        };
        let reifier = GlobalTermId::from_index(0).unwrap();
        let (mut remembered, mut given_up, mut without_list) = (0, 0, 0);
        for spare in (0..4096).step_by(STEP) {
            let operation = SegmentedOperation::new(limits(base + spare)).unwrap();
            let live = operation.evidence(()).live_bytes();
            // Every even source up to the last one.
            let mut lapsed = Lapsed::default();
            for at in 0..=LAPSED_SPANS + 1 {
                lapsed.push(2 * at..2 * at + 1, &operation).unwrap();
            }
            let Some(spans) = lapsed.spans() else {
                assert_eq!(operation.evidence(()).live_bytes(), live);
                without_list += 1;
                continue;
            };
            let (known, bytes) = operation
                .with_memo(|memo| {
                    let view = memo.open_view()?;
                    memo.remember_declaration(view, reifier, None, Some(spans))?;
                    let known: Vec<_> = (0..=2 * LAPSED_SPANS + 3)
                        .filter_map(|source| memo.declaration_lapsed(view, reifier, None, source))
                        .collect();
                    Ok((known, memo.bytes()))
                })
                .unwrap();
            if known.is_empty() {
                assert_eq!(bytes, 0, "{spare} spare bytes");
                given_up += 1;
            } else {
                assert!(
                    known
                        .iter()
                        .enumerate()
                        .all(|(at, &known)| known == (at % 2 == 0))
                );
                assert!(bytes > 0 && bytes <= (base + spare) / CEILING_SHARE);
                remembered += 1;
            }
        }
        assert!(remembered > 0 && given_up > 0 && without_list > 0);
    }

    /// A lookup that a provider failure ends is not an absence. The same lookup
    /// completed records one.
    #[test]
    fn a_failed_read_is_never_remembered() {
        let enabled = Arc::new(AtomicBool::new(false));
        let snapshot = snapshot(&enabled, 0);
        let source = SegmentedStackSource::Layer(0);
        for fails in [true, false] {
            let query = snapshot.query(limits(4_000_000)).unwrap();
            // Only the head has the last object, so layer 0 must be searched.
            let head = query.resident(SegmentedStackSource::Head).unwrap();
            let local = head
                .term_id_by_value(&iri(&format!("object/{}", NOTES - 1)))
                .unwrap();
            let id = query
                .intern_source_term(SegmentedStackSource::Head, local.index() as u64)
                .unwrap();
            enabled.store(fails, Ordering::Relaxed);
            let rows = query
                .quads_for_pattern(None, None, Some(id), crate::GraphMatch::Any)
                .count();
            let rows = rows
                + query
                    .annotation_quads_for_pattern(None, Some(id), crate::GraphMatch::Any)
                    .count();
            enabled.store(false, Ordering::Relaxed);
            let (remembered, held) = query.operation.inspect_memo(|memo| {
                let held = (memo.translations.len(), memo.declarations.len());
                (memo.translation(query.view, source, id), held)
            });
            if fails {
                assert_eq!(query.check_ready(), Err(REFUSAL));
                assert_eq!(held, (0, 0), "the refused lookup is the first one");
                assert!(annotations(&query).is_err(), "the failure stays");
            } else {
                assert_eq!(query.check_ready(), Ok(()));
                assert_eq!(remembered, Some(Address::Absent));
                assert_eq!(rows, REIFIERS);
            }
        }
    }

    /// The spans answer for the sources they cover and for no other.
    #[test]
    fn lapsed_spans_answer_every_source() {
        let spans = [0..2, 4..5];
        let answers: Vec<_> = (0..7).map(|source| applied_at(&spans, source)).collect();
        assert_eq!(answers, [true, true, false, false, true, false, false]);
        assert!(!applied_at(&[], 0));
    }
}
