// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use purrdf_lex::cbor::head::{self, ARRAY, UNSIGNED};
use std::io::{self, Write};

use super::certify_set::compare_partition;
use super::directory::BlankMap;
use super::packing::directories::{Directories, DirectoryChild, distance_savings};
use super::packing::{PageEntry, Storage, frame_error};
use super::source::SourceIndex;
use super::{
    BoundedBytes, MANIFEST_LIMIT, NativePacking, QuadOrder, ShardBound, SnapshotError,
    SnapshotLocation,
};
use crate::v2::fields::push;
use crate::v2::parity::RecordingWriter;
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
struct Partition<T> {
    lo: ShardBound,
    hi: ShardBound,
    target: T,
}

type Member<'a> = Partition<(&'a SnapshotSelection, Option<BlankMap>)>;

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

impl<T> Partition<T> {
    fn write_bounds(&self, out: &mut impl Write) -> io::Result<()> {
        out.write_all(&[0x83])?;
        self.lo.write(out)?;
        self.hi.write(out)
    }
}

impl Member<'_> {
    fn write(self, parent: u64, out: &mut impl Write) -> Result<(), SnapshotError> {
        self.write_bounds(out)?;
        let (selected, map) = self.target;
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
        if let Some(map) = map {
            out.write_all(if map.inverse.is_some() {
                &[0x84, 3]
            } else {
                &[0x83, 2]
            })?;
            head::write_head(out, UNSIGNED, map.count)?;
            map.forward.write_relative(out, parent)?;
            if let Some(inverse) = map.inverse {
                inverse.write_relative(out, parent)?;
            }
        } else {
            out.write_all(&[0x81, 1])?;
        }
        Ok(())
    }
}

impl DirectoryChild for Partition<SnapshotLocation> {
    type Family = ();
    const HEADER_BYTES: usize = 10;

    fn location(self) -> SnapshotLocation {
        self.target
    }

    fn prefix(out: &mut impl Write, (): ()) -> io::Result<()> {
        out.write_all(b"\x83\x66shards")
    }

    fn write(self, out: &mut impl Write, parent: u64) -> Result<(), SnapshotError> {
        self.write_bounds(out)?;
        self.target.write_relative(out, parent)
    }

    fn parent(first: Self, last: Self, target: SnapshotLocation) -> Self {
        Self {
            lo: first.lo,
            hi: last.hi,
            target,
        }
    }
}

/// A single pending inventory leaf. Each optional blank-map address contributes at
/// most nine bytes of distance; its actual width is checked at the emission offset.
#[derive(Default)]
struct MemberLeaf<'a> {
    entries: Vec<Member<'a>>,
    map_starts: Vec<u64>,
    maximum: u128,
}

impl<'a> MemberLeaf<'a> {
    fn header(n: usize) -> u128 {
        11 + head::head_len(n as u64) as u128
    }

    fn emit<W: Write>(
        &mut self,
        writer: &mut SnapshotWriter<W>,
        page: &mut BoundedBytes,
    ) -> Result<Partition<SnapshotLocation>, SnapshotError> {
        let parent = writer.position();
        page.0.clear();
        Partition::<SnapshotLocation>::prefix(page, ()).map_err(frame_error)?;
        page.write_all(&[0]).map_err(frame_error)?;
        head::write_head(page, ARRAY, self.entries.len() as u64).map_err(frame_error)?;
        for &member in &self.entries {
            member.write(parent, page).map_err(frame_error)?;
        }
        let bounds = Partition {
            lo: self.entries.first().map_or(ShardBound::First, |r| r.lo),
            hi: self.entries.last().map_or(ShardBound::End, |r| r.hi),
            target: writer.append_block(&page.0)?,
        };
        self.entries.clear();
        self.map_starts.clear();
        self.maximum = 0;
        Ok(bounds)
    }

    fn add<W: Write>(
        &mut self,
        writer: &mut SnapshotWriter<W>,
        page: &mut BoundedBytes,
        dirs: &mut Directories<Partition<SnapshotLocation>>,
        member: Member<'a>,
        packing: NativePacking,
        hard: usize,
    ) -> Result<(), SnapshotError> {
        let parent = writer.position();
        let mut size = 0;
        member.write(
            parent,
            &mut RecordingWriter {
                sink: &mut io::sink(),
                recorder: None,
                length: Some(&mut size),
            },
        )?;
        // Maps are appended in member order, forward root before inverse root.
        // Keep both starts in that order for the distance width calculation.
        let starts = member.target.1.into_iter().flat_map(|map| {
            core::iter::once(map.forward.start).chain(map.inverse.map(|loc| loc.start))
        });
        let maximum = starts.clone().fold(u128::from(size), |total, at| {
            total + 9 - head::head_len(parent - at) as u128
        });
        let header = Self::header(self.entries.len() + 1);
        let target = packing.target_bytes.min(hard) as u128;
        if !self.entries.is_empty() && header + self.maximum + maximum > target {
            let savings = distance_savings(parent, self.map_starts.len(), |at| {
                self.map_starts.partition_point(|&start| start < at)
            });
            if header + self.maximum - savings + u128::from(size) > target {
                let previous = self.emit(writer, page)?;
                dirs.add(writer, page, 0, previous)?;
            }
        }
        push(&mut self.entries, member)?;
        for at in starts {
            push(&mut self.map_starts, at)?;
        }
        self.maximum += maximum;
        if self.entries.len() == packing.page_records
            || Self::header(self.entries.len()) + self.maximum > hard as u128
        {
            // An address that only fits at its current width must be emitted before another map.
            let leaf = self.emit(writer, page)?;
            dirs.add(writer, page, 0, leaf)?;
        }
        Ok(())
    }
}

impl<W: Write> SnapshotWriter<W> {
    /// Emit an immutable public shard set to a forward-only output. Each input supplies
    /// the actual opened member and its independent source projection. Check its blank map
    /// and its exact partition of the global projection before emitting the directory.
    /// Multi-page blank maps include a global-to-local index when the frame limit
    /// can accommodate both roots in a member record.
    ///
    /// # Errors
    /// Rejects divergent sources, invalid or overlapping intervals, false mappings,
    /// insufficient capacity, exhausted memory or a failing output sink.
    pub fn write_shard_set(
        &mut self,
        source: &SnapshotProjection,
        order: QuadOrder,
        members: &[ShardInput<'_>],
        packing: NativePacking,
    ) -> Result<SnapshotLocation, SnapshotError> {
        self.write_shard_set_with_pages(source, order, members, packing, &[])
    }

    /// Append a shard set and complete paged descriptors in global ranks.
    /// Each family occurs at most once in the publication.
    ///
    /// # Errors
    /// Returns the errors of [`Self::write_shard_set`], invalid parameters,
    /// duplicate families or insufficient space for a complete descriptor.
    pub fn write_shard_set_with_pages(
        &mut self,
        source: &SnapshotProjection,
        order: QuadOrder,
        members: &[ShardInput<'_>],
        mut packing: NativePacking,
        requests: &[crate::v2::snapshot::PageRequest],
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
        let catalog = self.page_catalog(&global, requests, packing.page_records)?;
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
        let mut directories = Directories::new((), packing, hard);
        let mut page = BoundedBytes(Vec::new(), hard.saturating_sub(2));
        let mut leaf = MemberLeaf::default();
        lo = ShardBound::First;
        for member in members {
            let map = self.write_blank_map(member.blank_map, packing, hard)?;
            leaf.add(
                self,
                &mut page,
                &mut directories,
                Partition {
                    lo,
                    hi: member.upper,
                    target: (member.selected, map),
                },
                packing,
                hard,
            )?;
            lo = member.upper;
        }
        if members.is_empty() || !leaf.entries.is_empty() {
            let last = leaf.emit(self, &mut page)?;
            directories.add(self, &mut page, 0, last)?;
        }
        let directory = directories.finish(self, &mut page)?;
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
        crate::v2::snapshot::descriptor::pages::attach(&mut body, catalog, self.position())
            .map_err(frame_error)?;
        self.append_block(&body.0)
    }

    fn write_blank_map(
        &mut self,
        pairs: &[(u64, u64)],
        packing: NativePacking,
        hard: usize,
    ) -> Result<Option<BlankMap>, SnapshotError> {
        if pairs.is_empty() {
            return Ok(None);
        }
        // Upper bound for a one-member leaf with two finite fences, four
        // digests, two locations and every unsigned integer at full width.
        const DUAL_ROOT_LEAF: usize = 12 + 1 + 2 * 38 + 1 + 4 * 34 + 2 * 9 + 11 + 2 * 62;
        let start = self.position();
        let mut emit = |rows: &[(u64, u64)]| {
            self.set_family(
                0,
                rows.len(),
                |i| PageEntry::Graph(rows[i].0, rows[i].1),
                packing,
                hard,
            )
        };
        let forward = emit(pairs)?;
        let inverse = if forward.start != start && hard >= DUAL_ROOT_LEAF {
            let reversed = inverse_blank_map(pairs)?;
            Some(emit(&reversed)?)
        } else {
            None
        };
        Ok(Some(BlankMap {
            count: pairs.len() as u64,
            forward,
            inverse,
        }))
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
}

pub(in crate::v2) fn inverse_blank_map(
    pairs: &[(u64, u64)],
) -> Result<Vec<(u64, u64)>, SnapshotError> {
    let mut reversed = Vec::new();
    reversed.try_reserve_exact(pairs.len())?;
    reversed.extend(pairs.iter().map(|&(local, global)| (global, local)));
    reversed.sort_unstable();
    Ok(reversed)
}
