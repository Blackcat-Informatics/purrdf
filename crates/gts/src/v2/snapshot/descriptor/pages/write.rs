// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Emit complete records before their fences and their catalog.

use super::super::DescriptorEntry;
use super::{
    PageFamily, PageKey, PageRecord, SnapshotError, SnapshotLocation, SourceIndex, policy, push,
};
use crate::v2::fields::write_uint;
use crate::v2::snapshot::{
    DescriptorRef, SnapshotWriter, catalog::PAGE, native::BoundedBytes, writer::frame_location,
};
use purrdf_lex::cbor::head::{self, ARRAY};
use std::io::{self, Write};

/// One descriptor to include in the selected manifest. A family may occur
/// only once because the catalog is keyed by kind and revision.
#[derive(Clone, Copy, Debug)]
pub struct PageRequest {
    /// Complete projection law and parameters.
    pub family: PageFamily,
    /// Serve all of the family's classes in required invocations.
    pub required: bool,
}

impl PageFamily {
    pub(super) const fn parameters(self) -> ([u64; 3], usize) {
        match self {
            Self::Labels | Self::Tokens => ([0; 3], 0),
            Self::Statistics(g, p, k) | Self::Values(g, p, k) => ([g, p, k], 3),
            Self::Domains(g, p) | Self::Paths(g, p) => ([g, p, 0], 2),
        }
    }
}

fn numbers(out: &mut impl Write, values: &[u64]) -> io::Result<()> {
    head::write_head(out, ARRAY, values.len() as u64)?;
    for &n in values {
        write_uint(out, n)?;
    }
    Ok(())
}

impl PageRecord {
    fn write(&self, out: &mut impl Write, fence: bool) -> io::Result<()> {
        match &self.key {
            PageKey::Text(key, subject) => {
                let label = self.label.as_deref().filter(|_| !fence);
                out.write_all(&[if label.is_some() { 0x83 } else { 0x82 }])?;
                head::write_text(out, key)?;
                write_uint(out, *subject)?;
                if let Some(label) = label {
                    head::write_text(out, label)?;
                }
                Ok(())
            }
            PageKey::Totals(n, s, o) => numbers(out, &[1, *n, *s, *o]),
            PageKey::Frequency(o, n) => numbers(out, &[2, *o, *n]),
            PageKey::Predicates(list, n) => {
                out.write_all(&[0x83, 3])?;
                numbers(out, list)?;
                write_uint(out, *n)
            }
            PageKey::Domain(role, rank) => numbers(out, &[*role, *rank]),
            PageKey::Value(key, s, o) => {
                out.write_all(&[0x83])?;
                head::write_bytes(out, key)?;
                write_uint(out, *s)?;
                write_uint(out, *o)
            }
            PageKey::Component(n, c) => numbers(out, &[1, *n, *c]),
            PageKey::Edge(a, b) => numbers(out, &[2, *a, *b]),
            PageKey::Cycle(c) => numbers(out, &[3, *c]),
        }
    }
}

struct Child<'a> {
    first: &'a PageRecord,
    last: &'a PageRecord,
    location: SnapshotLocation,
}

impl Child<'_> {
    fn write(&self, out: &mut impl Write, parent: u64) -> Result<(), SnapshotError> {
        out.write_all(&[0x83])?;
        self.first.write(out, true)?;
        self.last.write(out, true)?;
        self.location.write_relative(out, parent)
    }
}

fn buffer() -> Result<BoundedBytes, SnapshotError> {
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(PAGE as usize)?;
    Ok(BoundedBytes(bytes, PAGE as usize))
}

fn capacity(error: SnapshotError) -> SnapshotError {
    match error {
        SnapshotError::Io(e) if e.kind() == io::ErrorKind::FileTooLarge => SnapshotError::Capacity,
        other => other,
    }
}

impl<W: Write> SnapshotWriter<W> {
    fn descriptor_page(&mut self, body: &BoundedBytes) -> Result<SnapshotLocation, SnapshotError> {
        if frame_location(self.position(), body.0.len(), self.max_decoded())?.encoded > PAGE {
            return Err(SnapshotError::Capacity);
        }
        self.append_block(&body.0)
    }

    // Accumulate one page at a time. Count the final array head and the
    // physical frame before accepting the next complete item.
    fn pack_page(
        &mut self,
        tag: &str,
        max: usize,
        mut write: impl FnMut(&mut BoundedBytes, usize, u64) -> Result<(), SnapshotError>,
    ) -> Result<(SnapshotLocation, usize), SnapshotError> {
        let mut body = buffer()?;
        body.write_all(&[0x82])?;
        head::write_text(&mut body, tag)?;
        let mut items = buffer()?;
        let mut n = 0;
        while n < max {
            let before = items.0.len();
            match write(&mut items, n, self.position()).map_err(capacity) {
                Ok(()) => {}
                Err(SnapshotError::Capacity) => {
                    items.0.truncate(before);
                    break;
                }
                Err(err) => return Err(err),
            }
            let total = body.0.len() + head::head_len((n + 1) as u64) + items.0.len();
            let fits = match frame_location(self.position(), total, self.max_decoded()) {
                Ok(loc) => loc.encoded <= PAGE,
                Err(SnapshotError::Capacity) => false,
                Err(e) => return Err(e),
            };
            if !fits {
                items.0.truncate(before);
                break;
            }
            n += 1;
        }
        if n == 0 {
            return Err(SnapshotError::Capacity);
        }
        head::write_head(&mut body, ARRAY, n as u64)?;
        body.write_all(&items.0)?;
        Ok((self.descriptor_page(&body)?, n))
    }

    fn paged_payload(
        &mut self,
        family: PageFamily,
        mut records: &[PageRecord],
        page_records: usize,
    ) -> Result<SnapshotLocation, SnapshotError> {
        let mut leaves = Vec::new();
        while !records.is_empty() {
            if leaves.len() == 64 * 64 {
                return Err(SnapshotError::Capacity);
            }
            let (location, n) =
                self.pack_page("rows", page_records.min(records.len()), |out, i, _| {
                    Ok(records[i].write(out, false)?)
                })?;
            push(
                &mut leaves,
                Child {
                    first: &records[0],
                    last: &records[n - 1],
                    location,
                },
            )?;
            records = &records[n..];
        }
        let mut indexes = Vec::new();
        let mut remaining = leaves.as_slice();
        while !remaining.is_empty() {
            if indexes.len() == 64 {
                return Err(SnapshotError::Capacity);
            }
            let (location, n) =
                self.pack_page("runs", remaining.len().min(64), |out, i, parent| {
                    remaining[i].write(out, parent)
                })?;
            push(
                &mut indexes,
                Child {
                    first: remaining[0].first,
                    last: remaining[n - 1].last,
                    location,
                },
            )?;
            remaining = &remaining[n..];
        }
        let mut body = buffer()?;
        body.write_all(&[0x85])?;
        head::write_text(&mut body, "pages")?;
        body.write_all(&<[u8; 2]>::from(family.codes()))?;
        let (params, n) = family.parameters();
        numbers(&mut body, &params[..n])?;
        head::write_head(&mut body, ARRAY, indexes.len() as u64)?;
        for index in indexes {
            index.write(&mut body, self.position())?;
        }
        self.descriptor_page(&body)
    }

    pub(in crate::v2::snapshot) fn page_catalog(
        &mut self,
        source: &SourceIndex<'_>,
        requests: &[PageRequest],
        page_records: usize,
    ) -> Result<Option<(u64, SnapshotLocation)>, SnapshotError> {
        if requests.is_empty() {
            return Ok(None);
        }
        if requests.len() > 6 {
            return Err(SnapshotError::Structure);
        }
        let mut ordered = Vec::new();
        ordered.try_reserve_exact(requests.len())?;
        ordered.extend_from_slice(requests);
        ordered.sort_unstable_by_key(|r| r.family.codes());
        if ordered
            .windows(2)
            .any(|w| w[0].family.codes() == w[1].family.codes())
        {
            return Err(SnapshotError::Structure);
        }
        let mut entries = Vec::new();
        let mut mask = 0;
        let mut count = requests.len();
        for PageRequest { family, required } in ordered {
            let (kind, revision) = family.codes();
            let (coverage, classes) = policy(kind, revision).ok_or(SnapshotError::Structure)?;
            let rows = family.derive(source)?;
            let payload = self
                .paged_payload(family, &rows, page_records)
                .map_err(capacity)?;
            if required {
                mask |= classes;
                count += classes.count_ones() as usize;
            }
            push(
                &mut entries,
                DescriptorEntry {
                    descriptor: DescriptorRef {
                        kind,
                        revision,
                        coverage,
                        payload,
                    },
                    requirement: if required { 1 } else { 2 },
                    classes,
                },
            )?;
        }
        // Six primary keys and at most eight secondary keys fit one leaf.
        let mut body = buffer()?;
        body.write_all(&[0x83, 4, 0])?;
        head::write_head(&mut body, ARRAY, count as u64)?;
        for entry in &entries {
            let d = entry.descriptor;
            body.write_all(&[0x82, 0x43, 1, d.kind, d.revision, 0x84])?;
            write_uint(&mut body, entry.requirement)?;
            write_uint(&mut body, d.coverage)?;
            head::write_head(&mut body, ARRAY, u64::from(entry.classes.count_ones()))?;
            for class in 1..=6 {
                if entry.classes & (1 << (class - 1)) != 0 {
                    body.write_all(&[class])?;
                }
            }
            d.payload.write_relative(&mut body, self.position())?;
        }
        for class in 1..=6 {
            for entry in &entries {
                if entry.requirement == 1 && entry.classes & (1 << (class - 1)) != 0 {
                    let d = entry.descriptor;
                    body.write_all(&[0x82, 0x44, 2, class, d.kind, d.revision, 0x82])?;
                    write_uint(&mut body, d.coverage)?;
                    d.payload.write_relative(&mut body, self.position())?;
                }
            }
        }
        Ok(Some((mask, self.descriptor_page(&body)?)))
    }
}

pub(in crate::v2::snapshot) fn attach(
    body: &mut BoundedBytes,
    catalog: Option<(u64, SnapshotLocation)>,
    parent: u64,
) -> Result<(), SnapshotError> {
    if let Some((mask, root)) = catalog {
        body.0[0] = 0x88;
        body.write_all(&[0x82])?;
        write_uint(body, mask)?;
        root.write_relative(body, parent)?;
    }
    Ok(())
}
