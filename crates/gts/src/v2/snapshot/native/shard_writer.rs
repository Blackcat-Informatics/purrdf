// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use purrdf_lex::cbor::head::{self, ARRAY, UNSIGNED};
use std::io::{self, Write};

use super::certify_set::compare_partition;
use super::packing::{PageEntry, Storage, frame_error};
use super::source::SourceIndex;
use super::{
    BoundedBytes, MANIFEST_LIMIT, NativePacking, QuadOrder, ShardBound, SnapshotError,
    SnapshotLocation,
};
use crate::v2::fields::push;
use crate::v2::snapshot::{SnapshotProjection, SnapshotSelection, SnapshotWriter};

/// Independent native member, its complete named projection and its global partition.
#[derive(Debug)]
pub struct ShardInput<'a> {
    /// Candidate opened under this member's actual P5 publication.
    pub selected: &'a SnapshotSelection,
    /// Independent local P3 projection of the selected member state.
    pub source: &'a SnapshotProjection,
    /// Exclusive upper bound in the set's partition order. The last member ends at infinity.
    pub upper: ShardBound,
    /// Ascending pairs of local and global P3 blank positions, covering all local blanks.
    pub blank_map: &'a [(u64, u64)],
}

#[derive(Clone, Copy)]
enum Target<'a> {
    Member(&'a SnapshotSelection, Option<(u64, SnapshotLocation)>),
    Page(SnapshotLocation),
}

#[derive(Clone, Copy)]
struct Partition<'a> {
    lo: ShardBound,
    hi: ShardBound,
    target: Target<'a>,
}

impl ShardBound {
    fn write(self, out: &mut impl Write) -> io::Result<()> {
        match self {
            Self::First => out.write_all(&[0x81, 0]),
            Self::End => out.write_all(&[0x81, 2]),
            Self::Key(key) => {
                out.write_all(&[0x85, 1])?;
                for n in key {
                    head::write_head(out, UNSIGNED, n)?;
                }
                Ok(())
            }
        }
    }
}

impl Partition<'_> {
    fn write(self, parent: u64, out: &mut impl Write) -> Result<(), SnapshotError> {
        out.write_all(&[0x83])?;
        self.lo.write(out)?;
        self.hi.write(out)?;
        match self.target {
            Target::Page(loc) => loc.write_relative(out, parent),
            Target::Member(selected, map) => {
                let b = selected.binding();
                out.write_all(&[0x87])?;
                for digest in [
                    selected.publication(),
                    b.state,
                    b.manifest.digest,
                    selected.dataset(),
                ] {
                    head::write_bytes(out, &digest)?;
                }
                head::write_head(out, UNSIGNED, selected.extent())?;
                head::write_head(out, UNSIGNED, selected.counts()[1])?;
                if let Some((count, loc)) = map {
                    out.write_all(&[0x83, 2])?;
                    head::write_head(out, UNSIGNED, count)?;
                    loc.write_relative(out, parent)?;
                } else {
                    out.write_all(&[0x81, 1])?;
                }
                Ok(())
            }
        }
    }
}

impl<W: Write> SnapshotWriter<W> {
    /// Emit an immutable public shard set to a forward-only output. Each input supplies
    /// the actual opened member and its independent source projection. Check its blank map
    /// and its exact partition of the global projection before emitting the directory.
    ///
    /// # Errors
    /// Rejects divergent sources, invalid or overlapping intervals, false mappings,
    /// insufficient capacity, exhausted memory or a failing output sink.
    pub fn write_shard_set(
        &mut self,
        source: &SnapshotProjection,
        order: QuadOrder,
        members: &[ShardInput<'_>],
        mut packing: NativePacking,
    ) -> Result<SnapshotLocation, SnapshotError> {
        if packing.fanout < 2 || packing.page_records == 0 || packing.target_bytes == 0 {
            return Err(SnapshotError::Capacity);
        }
        packing.inline = false;
        let hard = usize::try_from(self.max_decoded()).unwrap_or(usize::MAX);
        let mut global = SourceIndex::new(source)?;
        global.quads.sort_unstable_by_key(|&q| order.key(q));
        let mut covered = 0;
        let mut lo = ShardBound::First;
        for member in members {
            let p = member.selected;
            let b = p.binding();
            if p.layout_revision() != 1
                || b.state != *member.source.state()
                || b.variant != source.variant()
                || b.variant != member.source.variant()
                || p.dataset() != *member.source.dataset_digest()
            {
                return Err(SnapshotError::Selector);
            }
            if let ShardBound::Key(key) = member.upper {
                let [s, p, o, g] = order.spog(key);
                let n = global.terms.len() as u64;
                if [s, p, o].into_iter().any(|r| r == 0 || r > n) || g > n {
                    return Err(SnapshotError::Structure);
                }
            }
            if lo >= member.upper {
                return Err(SnapshotError::Structure);
            }
            let mut local = SourceIndex::new(member.source)?;
            if p.counts()
                != [
                    local.terms.len() as u64,
                    local.quads.len() as u64,
                    local.graphs.len() as u64,
                ]
                || !compare_partition(
                    &mut local,
                    &global,
                    member.blank_map,
                    order,
                    member.upper,
                    &mut covered,
                )?
            {
                return Err(SnapshotError::Selector);
            }
            lo = member.upper;
        }
        if covered != global.quads.len() || (!members.is_empty() && lo != ShardBound::End) {
            return Err(SnapshotError::Structure);
        }
        let dictionary = self.set_family(
            0,
            global.terms.len(),
            |i| PageEntry::Term(global.terms[i].0),
            packing,
            hard,
        )?;
        let graphs = self.set_family(
            1,
            global.graphs.len(),
            |i| {
                let (g, n) = global.graphs[i];
                PageEntry::Graph(g, n)
            },
            packing,
            hard,
        )?;
        let mut children = Vec::new();
        children.try_reserve_exact(members.len())?;
        lo = ShardBound::First;
        for member in members {
            let pairs = member.blank_map;
            let map = if pairs.is_empty() {
                None
            } else {
                Some((
                    pairs.len() as u64,
                    self.set_family(
                        0,
                        pairs.len(),
                        |i| {
                            let (a, b) = pairs[i];
                            PageEntry::Graph(a, b)
                        },
                        packing,
                        hard,
                    )?,
                ))
            };
            children.push(Partition {
                lo,
                hi: member.upper,
                target: Target::Member(member.selected, map),
            });
            lo = member.upper;
        }
        let directory = self.partition_pages(children, packing, hard)?;
        let mut body = BoundedBytes(Vec::new(), MANIFEST_LIMIT as usize - 2);
        body.write_all(&[0x87, 0, 2])?;
        head::write_bytes(&mut body, source.dataset_digest())?;
        for count in [global.terms.len(), global.quads.len(), global.graphs.len()] {
            head::write_head(&mut body, UNSIGNED, count as u64)?;
        }
        body.write_all(&[0x84, order as u8])?;
        for loc in [dictionary, graphs, directory] {
            loc.write_relative(&mut body, self.position())?;
        }
        self.append_block(&body.0)
    }

    fn set_family<'a>(
        &mut self,
        id: u8,
        n: usize,
        entry: impl Fn(usize) -> PageEntry<'a>,
        packing: NativePacking,
        hard: usize,
    ) -> Result<SnapshotLocation, SnapshotError> {
        match self.write_family(id, n, entry, packing, hard)? {
            Storage::Located(loc) => Ok(loc),
            Storage::Inline(_) => Err(SnapshotError::Structure),
        }
    }

    fn partition_pages(
        &mut self,
        mut level: Vec<Partition<'_>>,
        packing: NativePacking,
        hard: usize,
    ) -> Result<SnapshotLocation, SnapshotError> {
        let mut records = BoundedBytes(Vec::new(), hard);
        let mut single = BoundedBytes(Vec::new(), hard);
        let mut body = BoundedBytes(Vec::new(), hard.saturating_sub(2));
        for height in 0..=64 {
            let mut parents = Vec::new();
            let mut first = 0;
            loop {
                records.0.clear();
                let mut end = first;
                let limit = if height == 0 {
                    packing.page_records
                } else {
                    packing.fanout
                };
                while end < level.len() && end - first < limit {
                    single.0.clear();
                    level[end]
                        .write(self.position(), &mut single)
                        .map_err(frame_error)?;
                    let n = end - first + 1;
                    let bytes = 10_u128
                        + head::head_len(height) as u128
                        + head::head_len(n as u64) as u128
                        + records.0.len() as u128
                        + single.0.len() as u128;
                    if n > 1
                        && (bytes > hard as u128
                            || (bytes > packing.target_bytes as u128 && (height == 0 || n > 2)))
                    {
                        break;
                    }
                    if bytes > hard as u128 {
                        return Err(SnapshotError::Capacity);
                    }
                    records.write_all(&single.0).map_err(frame_error)?;
                    end += 1;
                }
                body.0.clear();
                body.write_all(b"\x83\x66shards").map_err(frame_error)?;
                head::write_head(&mut body, UNSIGNED, height).map_err(frame_error)?;
                head::write_head(&mut body, ARRAY, (end - first) as u64).map_err(frame_error)?;
                body.write_all(&records.0).map_err(frame_error)?;
                let page = self.append_block(&body.0)?;
                if first == 0 && end == level.len() {
                    return Ok(page);
                }
                push(
                    &mut parents,
                    Partition {
                        lo: level[first].lo,
                        hi: level[end - 1].hi,
                        target: Target::Page(page),
                    },
                )?;
                first = end;
                if end == level.len() {
                    break;
                }
            }
            if height > 0 && parents.len() >= level.len() {
                return Err(SnapshotError::Capacity);
            }
            level = parents;
        }
        Err(SnapshotError::Capacity)
    }
}
