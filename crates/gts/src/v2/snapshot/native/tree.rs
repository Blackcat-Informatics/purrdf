// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::ops::ControlFlow;

use super::{FamilyRoot, NativeManifest, NativeTermKey, QuadOrder};
use crate::v2::fields::{Fields, push};
use crate::v2::snapshot::{
    SnapshotBlock, SnapshotError, SnapshotLocation, SnapshotRangeInput, SnapshotReader,
    SnapshotRole,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Key<'a> {
    Term(NativeTermKey<'a>),
    Graph(u64),
    Quad([u64; 4]),
}

#[derive(Debug, Clone, Copy)]
pub(super) enum Record<'a> {
    Term(NativeTermKey<'a>),
    Graph(u64, u64),
    BlankMapping(u64, u64),
    Quad([u64; 4]),
}

#[derive(Debug, Clone, Copy)]
pub(super) enum Target<'a> {
    All,
    Rank(u64),
    Keys(Key<'a>, Key<'a>),
}

#[derive(Clone, Copy)]
struct Interval<'a> {
    first: u64,
    past: u64,
    low: Option<Key<'a>>,
    high: Option<Key<'a>>,
}

impl Target<'_> {
    fn overlaps(self, span: Interval<'_>) -> bool {
        match self {
            Self::All => true,
            Self::Rank(n) => (span.first..span.past).contains(&n),
            Self::Keys(a, b) => {
                span.low.is_none_or(|lo| lo <= b) && span.high.is_none_or(|hi| a < hi)
            }
        }
    }

    fn matches(self, ordinal: u64, key: Key<'_>) -> bool {
        match self {
            Self::All => true,
            Self::Rank(n) => n == ordinal,
            Self::Keys(a, b) => a <= key && key <= b,
        }
    }
}

/// A required child the range holder could not supply or the caller could not admit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MissingSnapshotBlock {
    /// Digest and extent of the deciding frame.
    pub location: SnapshotLocation,
    /// True when the caller's limits stopped the operation before the read.
    pub capacity: bool,
}

impl thin_rust_error::StructuredError for MissingSnapshotBlock {
    thin_rust_error::error_visit! {
        @record self { location, capacity } => "gts-snapshot-missing-block" {
            "location" => Record(&self.location), "capacity" => Boolean(self.capacity)
        }
    }
}

/// Physical evidence for a structurally checked scan within one manifest.
#[derive(Debug, Default)]
pub struct ScanEvidence {
    /// Verified deciding payloads, in visit order, beginning with the manifest.
    pub verified: Vec<[u8; 32]>,
    /// Unresolved child references. A scan containing any such entry is incomplete.
    pub missing: Vec<MissingSnapshotBlock>,
    /// At least one structurally verified result exceeded the materialization limit.
    pub output_limited: bool,
}

impl ScanEvidence {
    /// Add visits under the same manifest; the first identity is shared by every walk.
    pub(super) fn append(&mut self, other: Self) -> Result<(), SnapshotError> {
        let skip = usize::from(!self.verified.is_empty());
        self.verified
            .try_reserve(other.verified.len().saturating_sub(skip))?;
        self.missing.try_reserve(other.missing.len())?;
        self.verified.extend(other.verified.into_iter().skip(skip));
        self.missing.extend(other.missing);
        self.output_limited |= other.output_limited;
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Family {
    BlankMap,
    Terms,
    Graphs,
    Quads(QuadOrder),
}

impl Family {
    pub(super) fn id(self) -> usize {
        match self {
            Self::Terms | Self::BlankMap => 0,
            Self::Graphs => 1,
            Self::Quads(order) => order.family(),
        }
    }

    fn count(self, counts: [u64; 3]) -> u64 {
        match self {
            Self::Terms | Self::BlankMap => counts[0],
            Self::Graphs => counts[2],
            Self::Quads(_) => counts[1],
        }
    }

    fn key<'a>(self, fields: &mut Fields<'a>, terms: u64) -> Result<Key<'a>, SnapshotError> {
        Ok(match self {
            Self::Terms => Key::Term(NativeTermKey::read(fields)?),
            Self::BlankMap => Key::Graph(fields.uint()?),
            Self::Graphs => Key::Graph(graph_id(fields, terms)?),
            Self::Quads(order) => {
                fields.record(4)?;
                let key = [
                    fields.uint()?,
                    fields.uint()?,
                    fields.uint()?,
                    fields.uint()?,
                ];
                check_quad(order, key, terms)?;
                Key::Quad(key)
            }
        })
    }
}

fn check_quad(order: QuadOrder, key: [u64; 4], terms: u64) -> Result<(), SnapshotError> {
    let [s, p, o, g] = order.spog(key);
    if [s, p, o].into_iter().any(|n| n == 0 || n > terms) || g > terms {
        return Err(SnapshotError::Structure);
    }
    Ok(())
}

fn graph_id(fields: &mut Fields<'_>, terms: u64) -> Result<u64, SnapshotError> {
    let id = fields.uint()?;
    if id == 0 || id > terms {
        return Err(SnapshotError::Structure);
    }
    Ok(id)
}

#[derive(Clone, Copy)]
struct Entry<'a> {
    first: u64,
    key: Key<'a>,
    location: SnapshotLocation,
}

struct Walker<'a, R, V> {
    reader: &'a mut SnapshotReader<R>,
    cache: Option<&'a mut BlockCache>,
    family: Family,
    terms: u64,
    target: Target<'a>,
    evidence: &'a mut ScanEvidence,
    visit: &'a mut V,
}

impl<R, V> Walker<'_, R, V>
where
    R: SnapshotRangeInput,
    V: for<'b> FnMut(
        &mut SnapshotReader<R>,
        u64,
        Record<'b>,
    ) -> Result<ControlFlow<()>, SnapshotError>,
{
    fn entry<'b>(&self, f: &mut Fields<'b>, parent: u64) -> Result<Entry<'b>, SnapshotError> {
        f.record(3)?;
        Ok(Entry {
            first: f.uint()?,
            key: self.family.key(f, self.terms)?,
            location: SnapshotLocation::parse(f, parent)?,
        })
    }

    fn located(
        &mut self,
        loc: SnapshotLocation,
        span: Interval<'_>,
        height: Option<u64>,
    ) -> Result<(), SnapshotError> {
        let cached = self
            .cache
            .as_deref_mut()
            .and_then(|c| c.frames.remove(&loc.start));
        let reused = cached.is_some();
        let fetched = match cached {
            Some((old, _)) if old != loc => return Err(SnapshotError::Identity),
            Some((_, Cached::Checked(block))) => Ok(block),
            Some((_, Cached::Missing { capacity })) => Err(if capacity {
                SnapshotError::Capacity
            } else {
                SnapshotError::Withheld
            }),
            None => self.reader.read_block(loc, SnapshotRole::Block),
        };
        let block = match fetched {
            Ok(value) => value,
            Err(e @ (SnapshotError::Withheld | SnapshotError::Capacity)) => {
                if let Some(cache) = &mut self.cache {
                    cache.insert(
                        loc,
                        Cached::Missing {
                            capacity: matches!(e, SnapshotError::Capacity),
                        },
                    )?;
                }
                push(
                    &mut self.evidence.missing,
                    MissingSnapshotBlock {
                        location: loc,
                        capacity: matches!(e, SnapshotError::Capacity),
                    },
                )?;
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        let mut f = Fields::new(block.body());
        let width = f.array()?;
        let tag = f.uint()?;
        if f.uint()? != self.family.id() as u64 {
            return Err(SnapshotError::Structure);
        }
        match (tag, width) {
            (3, 3) if height.is_none_or(|h| h == 0) => {
                self.leaf(&mut f, span)?;
                f.finish()?;
                if !reused {
                    push(&mut self.evidence.verified, loc.digest)?;
                }
            }
            (2, 4) => {
                let h = f.uint()?;
                let n = f.array()?;
                if !(1..=64).contains(&h)
                    || height.is_some_and(|v| v != h)
                    || n == 0
                    || (height.is_none() && n < 2)
                    || n > span.past - span.first
                {
                    return Err(SnapshotError::Structure);
                }
                // Check every sibling fence before using one to exclude an interval.
                let mut check = f;
                let mut previous = None;
                for i in 0..n {
                    let e = self.entry(&mut check, loc.start)?;
                    if i == 0 && (e.first != span.first || span.low.is_some_and(|lo| lo != e.key))
                        || e.first >= span.past
                        || span.high.is_some_and(|hi| e.key >= hi)
                        || previous.is_some_and(|(first, key)| e.first <= first || e.key <= key)
                    {
                        return Err(SnapshotError::Structure);
                    }
                    previous = Some((e.first, e.key));
                }
                check.finish()?;
                if !reused {
                    push(&mut self.evidence.verified, loc.digest)?;
                }
                let mut current = self.entry(&mut f, loc.start)?;
                for i in 0..n {
                    if self.evidence.output_limited {
                        break;
                    }
                    let next = if i + 1 < n {
                        Some(self.entry(&mut f, loc.start)?)
                    } else {
                        None
                    };
                    let child = Interval {
                        first: current.first,
                        past: next.map_or(span.past, |e| e.first),
                        low: Some(current.key),
                        high: next.map_or(span.high, |e| Some(e.key)),
                    };
                    if self.target.overlaps(child) {
                        self.located(current.location, child, Some(h - 1))?;
                    }
                    if let Some(e) = next {
                        current = e;
                    }
                }
            }
            _ => return Err(SnapshotError::Structure),
        }
        if let Some(cache) = &mut self.cache {
            cache.insert(loc, Cached::Checked(block))?;
        }
        Ok(())
    }

    fn leaf(&mut self, f: &mut Fields<'_>, span: Interval<'_>) -> Result<(), SnapshotError> {
        let n = f.array()?;
        if n != span.past - span.first {
            return Err(SnapshotError::Structure);
        }
        let mut previous = None;
        let mut prior_quad = None;
        for i in 0..n {
            let ordinal = span.first + i;
            let (key, record) = match self.family {
                Family::Terms => {
                    let term = NativeTermKey::read(f)?;
                    if let NativeTermKey::Triple(_, ids) = term
                        && ids.iter().any(|id| id.get() > ordinal)
                    {
                        return Err(SnapshotError::Structure);
                    }
                    (Key::Term(term), Record::Term(term))
                }
                Family::BlankMap => {
                    f.record(2)?;
                    let local = f.uint()?;
                    (Key::Graph(local), Record::BlankMapping(local, f.uint()?))
                }
                Family::Graphs => {
                    f.record(2)?;
                    let id = graph_id(f, self.terms)?;
                    (Key::Graph(id), Record::Graph(id, f.uint()?))
                }
                Family::Quads(order) => {
                    let row = quad_record(f, prior_quad)?;
                    check_quad(order, row, self.terms)?;
                    prior_quad = Some(row);
                    (Key::Quad(row), Record::Quad(order.spog(row)))
                }
            };
            if previous.is_some_and(|p| p >= key)
                || span.high.is_some_and(|hi| key >= hi)
                || (i == 0 && span.low.is_some_and(|lo| lo != key))
            {
                return Err(SnapshotError::Structure);
            }
            if !self.evidence.output_limited && self.target.matches(ordinal, key) {
                if matches!(record, Record::Term(NativeTermKey::Triple(..)))
                    && let Some(cache) = &mut self.cache
                {
                    cache.defer_until_triple = false;
                }
                self.evidence.output_limited =
                    (self.visit)(self.reader, ordinal, record)?.is_break();
            }
            previous = Some(key);
        }
        Ok(())
    }
}

fn quad_record(f: &mut Fields<'_>, previous: Option<[u64; 4]>) -> Result<[u64; 4], SnapshotError> {
    let width = f.array()?;
    let Some(mut key) = previous else {
        if width != 4 {
            return Err(SnapshotError::Structure);
        }
        return Ok([f.uint()?, f.uint()?, f.uint()?, f.uint()?]);
    };
    let common = usize::try_from(f.uint()?).map_err(|_| SnapshotError::Structure)?;
    if common >= 4 || width != 5 - common as u64 {
        return Err(SnapshotError::Structure);
    }
    let previous = key[common];
    for v in &mut key[common..] {
        *v = f.uint()?;
    }
    if key[common] <= previous {
        return Err(SnapshotError::Structure);
    }
    Ok(key)
}

impl NativeManifest<'_> {
    pub(super) fn family(&self, family: Family) -> Option<FamilyTree<'_>> {
        Some(FamilyTree {
            manifest: self.selection.binding().manifest.digest,
            root: self.roots[family.id()]?,
            terms: self.selection.counts()[0],
            count: family.count(self.selection.counts()),
            family,
        })
    }

    pub(super) fn walk<R, V>(
        &self,
        reader: &mut SnapshotReader<R>,
        family: Family,
        target: Target<'_>,
        visit: &mut V,
    ) -> Result<ScanEvidence, SnapshotError>
    where
        R: SnapshotRangeInput,
        V: for<'b> FnMut(u64, Record<'b>) -> Result<ControlFlow<()>, SnapshotError>,
    {
        self.family(family)
            .ok_or(SnapshotError::Structure)?
            .walk(reader, target, visit)
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct FamilyTree<'a> {
    pub(super) manifest: [u8; 32],
    pub(super) root: FamilyRoot<'a>,
    pub(super) terms: u64,
    pub(super) count: u64,
    pub(super) family: Family,
}

/// Verified role-2 frames in one immutable representation for this operation only.
#[derive(Default)]
pub(super) struct BlockCache {
    frames: crate::FastMap<u64, (SnapshotLocation, Cached)>,
    defer_until_triple: bool,
}

enum Cached {
    Checked(SnapshotBlock),
    Missing { capacity: bool },
}

impl BlockCache {
    /// The rank lookup discovers its term kind at the leaf. A compound result
    /// retains the deciding leaf and ancestors as the first walk unwinds.
    pub(super) fn for_expansion() -> Self {
        Self {
            defer_until_triple: true,
            ..Self::default()
        }
    }

    fn insert(&mut self, loc: SnapshotLocation, frame: Cached) -> Result<(), SnapshotError> {
        if !self.defer_until_triple {
            self.frames.try_reserve(1)?;
            self.frames.insert(loc.start, (loc, frame));
        }
        Ok(())
    }
}

/// Walk a family under either a single-layout or a shard-set manifest.
impl FamilyTree<'_> {
    pub(super) fn walk<R, V>(
        self,
        reader: &mut SnapshotReader<R>,
        target: Target<'_>,
        visit: &mut V,
    ) -> Result<ScanEvidence, SnapshotError>
    where
        R: SnapshotRangeInput,
        V: for<'b> FnMut(u64, Record<'b>) -> Result<ControlFlow<()>, SnapshotError>,
    {
        self.read(reader, None, target, &mut |_, i, row| visit(i, row))
    }

    pub(super) fn read<R, V>(
        self,
        reader: &mut SnapshotReader<R>,
        cache: Option<&mut BlockCache>,
        target: Target<'_>,
        visit: &mut V,
    ) -> Result<ScanEvidence, SnapshotError>
    where
        R: SnapshotRangeInput,
        V: for<'b> FnMut(
            &mut SnapshotReader<R>,
            u64,
            Record<'b>,
        ) -> Result<ControlFlow<()>, SnapshotError>,
    {
        let Self {
            manifest,
            root,
            terms,
            count,
            family,
        } = self;
        let mut evidence = ScanEvidence::default();
        push(&mut evidence.verified, manifest)?;
        let span = Interval {
            first: 0,
            past: count,
            low: None,
            high: None,
        };
        let mut w = Walker {
            reader,
            cache,
            family,
            terms,
            target,
            evidence: &mut evidence,
            visit,
        };
        match root {
            FamilyRoot::Located(loc) => w.located(loc, span, None)?,
            FamilyRoot::Inline(bytes) => {
                let mut f = Fields::new(bytes);
                w.leaf(&mut f, span)?;
                f.finish()?;
            }
        }
        Ok(evidence)
    }
}
