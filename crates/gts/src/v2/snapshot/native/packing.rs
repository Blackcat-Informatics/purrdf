// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::io::{self, Write};

use purrdf_lex::cbor::head::{self, ARRAY, UNSIGNED};

use super::source::SourceIndex;
use super::tree::{Family, Key};
use super::{BoundedBytes, MANIFEST_LIMIT, NativeTermKey, QuadOrder, SnapshotError};
use crate::v2::fields::push;
use crate::v2::snapshot::{SnapshotLocation, SnapshotProjection, SnapshotWriter};

pub(super) mod directories;
use directories::Directories;

/// Physical choices for one native layout. Every packing certifies the same logical projection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativePacking {
    /// Target decoded bytes per page and directory, including its role.
    pub target_bytes: usize,
    /// Maximum records in one leaf.
    pub page_records: usize,
    /// Maximum children in one directory. At least two are required.
    pub fanout: usize,
    /// Permit complete single-page families inside the bounded manifest.
    pub inline: bool,
}

impl Default for NativePacking {
    fn default() -> Self {
        Self {
            target_bytes: 16 * 1024,
            page_records: usize::MAX,
            fanout: usize::MAX,
            inline: true,
        }
    }
}

#[derive(Clone, Copy)]
struct Child<'a> {
    first: u64,
    key: Key<'a>,
    location: SnapshotLocation,
}

impl Key<'_> {
    fn write(self, out: &mut impl Write) -> io::Result<()> {
        match self {
            Self::Term(k) => k.write(out),
            Self::Graph(n) => head::write_head(out, UNSIGNED, n),
            Self::Quad(key) => quad(out, key, None),
        }
    }
}

impl directories::DirectoryChild for Child<'_> {
    type Family = u8;
    const HEADER_BYTES: usize = 5;

    fn location(self) -> SnapshotLocation {
        self.location
    }

    fn prefix(out: &mut impl Write, id: u8) -> io::Result<()> {
        out.write_all(&[0x84, 2, id])
    }

    fn parent(first: Self, _: Self, location: SnapshotLocation) -> Self {
        Self { location, ..first }
    }

    fn write(self, out: &mut impl Write, parent: u64) -> Result<(), SnapshotError> {
        out.write_all(&[0x83])?;
        head::write_head(out, UNSIGNED, self.first)?;
        self.key.write(out)?;
        self.location.write_relative(out, parent)
    }
}

#[derive(Clone, Copy)]
pub(super) enum PageEntry<'a> {
    Term(NativeTermKey<'a>),
    Graph(u64, u64),
    Quad([u64; 4]),
}

impl PageEntry<'_> {
    fn write(self, out: &mut impl Write, previous: Option<Self>) -> io::Result<()> {
        match self {
            Self::Term(term) => term.write(out),
            Self::Graph(g, n) => {
                out.write_all(&[0x82])?;
                head::write_head(out, UNSIGNED, g)?;
                head::write_head(out, UNSIGNED, n)
            }
            Self::Quad(row) => quad(
                out,
                row,
                previous.and_then(|old| match old {
                    Self::Quad(k) => Some(k),
                    _ => None,
                }),
            ),
        }
    }
}

impl<'a> PageEntry<'a> {
    const fn key(self) -> Key<'a> {
        match self {
            Self::Term(term) => Key::Term(term),
            Self::Graph(g, _) => Key::Graph(g),
            Self::Quad(k) => Key::Quad(k),
        }
    }
}

fn quad(out: &mut impl Write, key: [u64; 4], previous: Option<[u64; 4]>) -> io::Result<()> {
    let suffix = if let Some(last) = previous {
        let common = key
            .into_iter()
            .zip(last)
            .take_while(|(a, b)| a == b)
            .count();
        head::write_head(out, ARRAY, (5 - common) as u64)?;
        head::write_head(out, UNSIGNED, common as u64)?;
        &key[common..]
    } else {
        out.write_all(&[0x84])?;
        &key[..]
    };
    for &n in suffix {
        head::write_head(out, UNSIGNED, n)?;
    }
    Ok(())
}

pub(super) enum Storage {
    Inline(Vec<u8>),
    Located(SnapshotLocation),
}

impl SnapshotProjection {
    /// Publish just this projection in a fresh bounded object. The returned
    /// pin identifies its sole publication. No source bytes precede the layout.
    ///
    /// # Errors
    /// Returns the native layout, storage or publication failure, including
    /// exhaustion of the total output size or per-frame limit.
    pub fn standalone(
        &self,
        packing: NativePacking,
        requests: &[crate::v2::snapshot::PageRequest],
        max_bytes: usize,
        max_frame: u64,
    ) -> Result<(Vec<u8>, [u8; 32]), SnapshotError> {
        self.publish_bounded(max_bytes, max_frame, |layout| {
            layout.write_native_with_pages(self, packing, &[], requests)
        })
    }

    /// Publish a bounded public shard set in SPOG order with the requested
    /// page families. Supply opened member publications and their complete
    /// source projections. Member objects remain separately addressed.
    ///
    /// # Errors
    /// Returns a partition, map or publication failure, including exhaustion
    /// of the page, frame or total byte budget.
    pub fn standalone_shards(
        &self,
        members: &[super::ShardInput<'_>],
        packing: NativePacking,
        requests: &[crate::v2::snapshot::PageRequest],
        max_bytes: usize,
        max_frame: u64,
    ) -> Result<(Vec<u8>, [u8; 32]), SnapshotError> {
        self.publish_bounded(max_bytes, max_frame, |layout| {
            layout.write_shard_set_with_pages(self, QuadOrder::Spog, members, packing, requests)
        })
    }

    fn publish_bounded(
        &self,
        max_bytes: usize,
        max_frame: u64,
        emit: impl FnOnce(&mut SnapshotWriter<BoundedBytes>) -> Result<SnapshotLocation, SnapshotError>,
    ) -> Result<(Vec<u8>, [u8; 32]), SnapshotError> {
        use crate::v2::snapshot::{SnapshotBinding, SnapshotOffer};
        let mut layout = SnapshotWriter::new(BoundedBytes(Vec::new(), max_bytes), 0, max_frame)?;
        let manifest = emit(&mut layout)?;
        let offset = layout.position();
        let writer = SnapshotWriter::new(layout.into_inner(), offset, max_frame)?;
        let (sink, pin) = writer.publish(&[SnapshotOffer {
            binding: SnapshotBinding {
                variant: self.variant(),
                state: *self.state(),
                manifest,
                authority: None,
            },
            dataset: *self.dataset_digest(),
            // A single selection has no relative ordering peers.
            position: (0, 1),
        }])?;
        Ok((sink.0, pin))
    }
}

impl<W: Write> SnapshotWriter<W> {
    /// Append a revision-one dictionary, inventory, and the four required quad families.
    /// `additional` selects further permutations to certify. The returned manifest can
    /// be used in a public offer. All children are emitted to the sink before their parent.
    ///
    /// # Errors
    /// A fitting physical layout requires at least one complete record per page, enough space
    /// for a branching directory, and a manifest within the format and writer limits.
    pub fn write_native_layout(
        &mut self,
        projection: &SnapshotProjection,
        packing: NativePacking,
        additional: &[QuadOrder],
    ) -> Result<SnapshotLocation, SnapshotError> {
        self.write_native_with_pages(projection, packing, additional, &[])
    }

    /// Append a native layout with complete paged descriptors. Each request
    /// names a unique catalog family. Page records use the layout's leaf limit.
    ///
    /// # Errors
    /// Returns the layout errors of [`Self::write_native_layout`], invalid
    /// parameters, duplicate families or insufficient space for a complete tree.
    /// Publish only after this method succeeds.
    pub fn write_native_with_pages(
        &mut self,
        projection: &SnapshotProjection,
        packing: NativePacking,
        additional: &[QuadOrder],
        requests: &[crate::v2::snapshot::PageRequest],
    ) -> Result<SnapshotLocation, SnapshotError> {
        if packing.page_records == 0 || packing.fanout < 2 || packing.target_bytes == 0 {
            return Err(SnapshotError::Capacity);
        }
        let mut source = SourceIndex::new(projection)?;
        let hard = usize::try_from(self.max_decoded()).unwrap_or(usize::MAX);
        let catalog = self.page_catalog(&source, requests, packing.page_records)?;
        let mut roots = Vec::new();
        let orders = QuadOrder::ALL
            .into_iter()
            .filter(|o| o.family() <= 5 || additional.contains(o));
        for family in [Family::Terms, Family::Graphs]
            .into_iter()
            .chain(orders.map(Family::Quads))
        {
            let count = match family {
                Family::BlankMap => unreachable!("single-layout families exclude set blank maps"),
                Family::Terms => source.terms.len(),
                Family::Graphs => source.graphs.len(),
                Family::Quads(order) => {
                    source.quads.sort_unstable_by_key(|&q| order.key(q));
                    source.quads.len()
                }
            };
            let entry = |i: usize| match family {
                Family::BlankMap => unreachable!("single-layout families exclude set blank maps"),
                Family::Terms => PageEntry::Term(source.terms[i].0),
                Family::Graphs => {
                    let (g, n) = source.graphs[i];
                    PageEntry::Graph(g, n)
                }
                Family::Quads(order) => PageEntry::Quad(order.key(source.quads[i])),
            };
            let id = family.id() as u8;
            let root = self.write_family(id, count, entry, packing, hard)?;
            push(&mut roots, (id, root))?;
        }
        let counts = [source.terms.len(), source.quads.len(), source.graphs.len()];
        let limit = hard.min(MANIFEST_LIMIT as usize);
        loop {
            // At most eleven bounded single-page candidates are retained. Recompute actual
            // relative lengths after a spill, so every fitting inline manifest is admitted.
            let mut body = BoundedBytes(Vec::new(), usize::MAX);
            body.write_all(&[0x87, 0, 1])?;
            head::write_bytes(&mut body, projection.dataset_digest())?;
            for count in counts {
                head::write_head(&mut body, UNSIGNED, count as u64)?;
            }
            head::write_head(&mut body, ARRAY, roots.len() as u64)?;
            for (id, root) in &roots {
                body.write_all(&[0x82, *id])?;
                match root {
                    Storage::Located(loc) => loc.write_relative(&mut body, self.position())?,
                    Storage::Inline(page) => {
                        body.write_all(&[0x82, 3])?;
                        body.write_all(&page[3..])?;
                    }
                }
            }
            crate::v2::snapshot::descriptor::pages::attach(&mut body, catalog, self.position())?;
            if body.0.len().saturating_add(2) <= limit {
                return self.append_block(&body.0);
            }
            let Some((_, slot)) = roots
                .iter_mut()
                .filter(|(_, r)| matches!(r, Storage::Inline(_)))
                .max_by_key(|(_, r)| match r {
                    Storage::Inline(page) => page.len(),
                    Storage::Located(_) => 0,
                })
            else {
                return Err(SnapshotError::Capacity);
            };
            let Storage::Inline(page) = slot else {
                unreachable!("filtered inline family")
            };
            *slot = Storage::Located(self.append_block(page)?);
        }
    }

    pub(super) fn write_family<'a>(
        &mut self,
        id: u8,
        count: usize,
        entry: impl Fn(usize) -> PageEntry<'a>,
        packing: NativePacking,
        hard: usize,
    ) -> Result<Storage, SnapshotError> {
        let mut directories = Directories::new(id, packing, hard);
        let target = packing.target_bytes.min(hard);
        let mut first = 0;
        let mut pieces = BoundedBytes(Vec::new(), hard);
        let mut encoded = BoundedBytes(Vec::new(), hard);
        let mut page = BoundedBytes(Vec::new(), hard.saturating_sub(2));
        loop {
            pieces.0.clear();
            let mut end = first;
            let mut prev = None;
            while end < count && end - first < packing.page_records {
                let record = entry(end);
                encoded.0.clear();
                record.write(&mut encoded, prev).map_err(frame_error)?;
                let size = 5u128
                    + head::head_len((end - first + 1) as u64) as u128
                    + pieces.0.len() as u128
                    + encoded.0.len() as u128;
                if end > first && size > target as u128 {
                    break;
                }
                if size > hard as u128 {
                    return Err(SnapshotError::Capacity);
                }
                pieces.write_all(&encoded.0).map_err(frame_error)?;
                end += 1;
                prev = Some(record);
            }
            let n = end - first;
            page.0.clear();
            page.write_all(&[0x83, 3, id]).map_err(frame_error)?;
            head::write_head(&mut page, ARRAY, n as u64).map_err(frame_error)?;
            page.write_all(&pieces.0).map_err(frame_error)?;
            if first == 0 && end == count {
                return if packing.inline && page.0.len() <= MANIFEST_LIMIT as usize {
                    Ok(Storage::Inline(page.0))
                } else {
                    self.append_block(&page.0).map(Storage::Located)
                };
            }
            let location = self.append_block(&page.0)?;
            directories.add(
                self,
                &mut page,
                0,
                Child {
                    first: first as u64,
                    key: entry(first).key(),
                    location,
                },
            )?;
            if end == count {
                break;
            }
            first = end;
        }
        directories.finish(self, &mut page).map(Storage::Located)
    }
}

pub(in crate::v2::snapshot) fn frame_error(err: impl Into<SnapshotError>) -> SnapshotError {
    match err.into() {
        SnapshotError::Io(e) if e.kind() == io::ErrorKind::FileTooLarge => SnapshotError::Capacity,
        other => other,
    }
}
