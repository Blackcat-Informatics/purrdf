// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use super::shards::NativeShardSet;
use super::tree::{Family, Key, Record, Target};
use super::{NativePattern, QuadOrder, ScanEvidence, SnapshotError, SnapshotLocation};
use crate::v2::fields::{Fields, push};
use crate::v2::snapshot::{SnapshotRangeInput, SnapshotReader, SnapshotRole};
use purrdf_hash::error::{ErrorValue, StructuredError};

/// Limit of a half-open shard interval, in the selected set's declared order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ShardBound {
    /// Before every finite global key.
    First,
    /// A global rank tuple in partition order.
    Key([u64; 4]),
    /// Beyond every finite global key.
    End,
}

impl StructuredError for ShardBound {
    purrdf_hash::error_visit! {
        First => "gts-shard-bound-first" {},
        Key(slots) => "gts-shard-bound-key" {
            "ranks" => List(slots.iter().map(|&rank| ErrorValue::Unsigned(u128::from(rank))))
        },
        End => "gts-shard-bound-end" {}
    }
}

impl ShardBound {
    fn read(f: &mut Fields<'_>, terms: u64, order: QuadOrder) -> Result<Self, SnapshotError> {
        match (f.array()?, f.uint()?) {
            (1, 0) => Ok(Self::First),
            (1, 2) => Ok(Self::End),
            (5, 1) => {
                let key = [f.uint()?, f.uint()?, f.uint()?, f.uint()?];
                let [s, p, o, g] = order.spog(key);
                if [s, p, o].into_iter().any(|rank| rank == 0 || rank > terms) || g > terms {
                    return Err(SnapshotError::Structure);
                }
                Ok(Self::Key(key))
            }
            _ => Err(SnapshotError::Structure),
        }
    }
}

/// Global keys from the inclusive lower bound through the exclusive upper bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShardInterval {
    /// Inclusive lower fence.
    pub lower: ShardBound,
    /// Exclusive upper fence.
    pub upper: ShardBound,
}

impl StructuredError for ShardInterval {
    purrdf_hash::error_visit! {
        @record self { lower, upper } => "gts-shard-interval" {
            "lower" => Record(&self.lower), "upper" => Record(&self.upper)
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct BlankMap {
    pub(super) count: u64,
    pub(super) root: SnapshotLocation,
}

/// A selected interval and the publication that must cover it.
#[derive(Debug, Clone, Copy)]
pub struct ShardMember {
    /// Part of the global partition claimed by this member.
    pub interval: ShardInterval,
    /// P5 pin of the independent publication.
    pub publication: [u8; 32],
    /// Selected member source state.
    pub state: [u8; 32],
    /// Selected local manifest.
    pub manifest: [u8; 32],
    /// Digest of the independently projected member.
    pub dataset: [u8; 32],
    /// Total bytes in this immutable representation.
    pub extent: u64,
    /// Number of projected quads in this member.
    pub count: u64,
    pub(super) mapping: Option<BlankMap>,
}

impl ShardMember {
    fn read(
        f: &mut Fields<'_>,
        parent: u64,
        interval: ShardInterval,
    ) -> Result<Self, SnapshotError> {
        f.record(7)?;
        let publication = *f.fixed_bytes()?;
        let state = *f.fixed_bytes()?;
        let manifest = *f.fixed_bytes()?;
        let dataset = *f.fixed_bytes()?;
        let extent = f.uint()?;
        let count = f.uint()?;
        let mapping = match (f.array()?, f.uint()?) {
            (1, 1) => None,
            (3, 2) => {
                let count = f.uint()?;
                if count == 0 {
                    return Err(SnapshotError::Structure);
                }
                Some(BlankMap {
                    count,
                    root: SnapshotLocation::parse(f, parent)?,
                })
            }
            _ => return Err(SnapshotError::Structure),
        };
        Ok(Self {
            interval,
            publication,
            state,
            manifest,
            dataset,
            extent,
            count,
            mapping,
        })
    }
}

/// One missing publication or authenticated block, and the interval it could affect.
#[derive(Debug, Clone, Copy)]
pub struct MissingShard {
    /// Affected global partition.
    pub interval: ShardInterval,
    /// Expected independent publication when a member is involved.
    pub publication: Option<[u8; 32]>,
    /// Authenticated block, when a parent supplied one.
    pub block: Option<SnapshotLocation>,
    /// True when the caller's limits refused the operation.
    pub capacity: bool,
}

impl StructuredError for MissingShard {
    purrdf_hash::error_visit! {
        @record self { interval, publication, block, capacity } => "gts-shard-missing" {
            "interval" => Record(&self.interval),
            "publication" => Value(self.publication.as_ref().map_or(ErrorValue::Absent, |p| ErrorValue::Bytes(p))),
            "block" => Value(self.block.as_ref().map_or(ErrorValue::Absent, |b| ErrorValue::Record(b))),
            "capacity" => Boolean(self.capacity)
        }
    }
}

/// Members whose registered intervals overlap the requested global range.
#[derive(Debug, Default)]
pub struct ShardInventory {
    /// Verified routing pages in traversal order.
    pub verified: Vec<[u8; 32]>,
    /// Members in partition order.
    pub members: Vec<ShardMember>,
    /// Deciding intervals left unresolved.
    pub missing: Vec<MissingShard>,
}

struct Page {
    span: ShardInterval,
    loc: SnapshotLocation,
    height: Option<u64>,
}

impl NativeShardSet {
    /// Enumerate the deciding member pins for a pattern after checking every visited boundary.
    /// The inventory authenticates the publication's membership claims. Source rows require
    /// certification of the complete set.
    ///
    /// # Errors
    /// Returns a malformed interval or page, transport failure, or allocation failure.
    pub fn inventory<R: SnapshotRangeInput>(
        &self,
        reader: &mut SnapshotReader<R>,
        pattern: NativePattern,
    ) -> Result<ShardInventory, SnapshotError> {
        let Target::Keys(Key::Quad(lo), Key::Quad(hi)) = pattern.bounds(self.roots.order) else {
            return Err(SnapshotError::Structure);
        };
        let mut out = ShardInventory::default();
        let mut pending = Vec::new();
        let full = ShardInterval {
            lower: ShardBound::First,
            upper: ShardBound::End,
        };
        push(&mut out.verified, self.identity.manifest)?;
        push(
            &mut pending,
            Page {
                span: full,
                loc: self.roots.inventory,
                height: None,
            },
        )?;
        while let Some(Page { span, loc, height }) = pending.pop() {
            let block = match reader.read_block(loc, SnapshotRole::Block) {
                Err(err @ (SnapshotError::Capacity | SnapshotError::Withheld)) => {
                    push(
                        &mut out.missing,
                        MissingShard {
                            interval: span,
                            publication: None,
                            block: Some(loc),
                            capacity: matches!(err, SnapshotError::Capacity),
                        },
                    )?;
                    continue;
                }
                result => result?,
            };
            let mut f = Fields::new(block.body());
            f.record(3)?;
            if f.text()? != "shards" {
                return Err(SnapshotError::Structure);
            }
            let h = f.uint()?;
            let n = f.array()?;
            if h > 64
                || height.is_some_and(|v| v != h)
                || (n == 0 && (height.is_some() || h != 0 || self.counts[1] != 0))
            {
                return Err(SnapshotError::Structure);
            }
            let mut previous = span.lower;
            let first = pending.len();
            for _ in 0..n {
                f.record(3)?;
                let lower = ShardBound::read(&mut f, self.counts[0], self.roots.order)?;
                let upper = ShardBound::read(&mut f, self.counts[0], self.roots.order)?;
                if lower != previous || lower >= upper || upper > span.upper {
                    return Err(SnapshotError::Structure);
                }
                previous = upper;
                let interval = ShardInterval { lower, upper };
                let intersects = lower <= ShardBound::Key(hi) && ShardBound::Key(lo) < upper;
                if h == 0 {
                    let member = ShardMember::read(&mut f, loc.start, interval)?;
                    if intersects {
                        push(&mut out.members, member)?;
                    }
                } else {
                    let child = SnapshotLocation::parse(&mut f, loc.start)?;
                    if intersects {
                        push(
                            &mut pending,
                            Page {
                                span: interval,
                                loc: child,
                                height: Some(h - 1),
                            },
                        )?;
                    }
                }
            }
            f.finish()?;
            if n != 0 && previous != span.upper {
                return Err(SnapshotError::Structure);
            }
            pending[first..].reverse();
            push(&mut out.verified, loc.digest)?;
        }
        Ok(out)
    }

    pub(super) fn blanks<R: SnapshotRangeInput>(
        &self,
        reader: &mut SnapshotReader<R>,
        member: &ShardMember,
    ) -> Result<(Vec<(u64, u64)>, ScanEvidence), SnapshotError> {
        use core::ops::ControlFlow;
        let mut rows = Vec::new();
        let evidence = if let Some(mapping) = member.mapping {
            self.family(Family::BlankMap, mapping.root, mapping.count)
                .walk(reader, Target::All, &mut |_, record| {
                    let Record::BlankMapping(local, global) = record else {
                        return Err(SnapshotError::Structure);
                    };
                    push(&mut rows, (local, global))?;
                    Ok(ControlFlow::Continue(()))
                })?
        } else {
            ScanEvidence::default()
        };
        Ok((rows, evidence))
    }
}
