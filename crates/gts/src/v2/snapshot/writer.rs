// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use super::catalog::{CLOSE, FANOUT, LOCATOR, PAGE, opener};
use super::transport::HEADER;
use super::{
    CertifiedDerivation, PublicCheckpoint, SnapshotBinding, SnapshotError, SnapshotLocation,
    SnapshotRole, SnapshotSelector,
};
use crate::cose::SigningKeyRef;
use crate::v2::fields::{Fields, write_option};
use crate::v2::writer::{
    Buffer, prepare_snapshot_authority, snapshot_commit, write_snapshot_frame,
};
use crate::v2::{Range, SegmentWriteError};
use purrdf_lex::cbor::head;
use std::io::Write;

/// A previously certified public offer in the selected source inventory.
#[derive(Clone, Copy, Debug)]
pub struct SnapshotOffer {
    /// State, projection and immutable occurrences.
    pub binding: SnapshotBinding,
    /// Projected dataset digest.
    pub dataset: [u8; 32],
    /// Segment and frame of the first P3-eligible occurrence of the named state.
    pub position: (u64, u64),
}

/// A non-seekable writer. Authority to publish and certify offers belongs to the caller.
#[derive(Debug)]
pub struct SnapshotWriter<W> {
    sink: W,
    position: u64,
    previous: Option<[u8; 32]>,
    max_decoded: u64,
}

impl<W: Write> SnapshotWriter<W> {
    /// Begin a new native block segment at the given offset.
    ///
    /// # Errors
    /// Returns a sink failure or an overflowing extent.
    pub fn new(mut sink: W, position: u64, max_decoded: u64) -> Result<Self, SnapshotError> {
        let end = position
            .checked_add(HEADER.len() as u64)
            .ok_or(SnapshotError::Extent)?;
        sink.write_all(&HEADER)?;
        Ok(Self {
            sink,
            position: end,
            previous: Some(opener()),
            max_decoded,
        })
    }

    /// Absolute start of the next frame, used to encode child locations.
    #[must_use]
    pub const fn position(&self) -> u64 {
        self.position
    }

    /// Maximum decoded payload length, including the native role and array.
    #[must_use]
    pub const fn max_decoded(&self) -> u64 {
        self.max_decoded
    }

    /// Recover the sink at the current position.
    #[must_use]
    pub fn into_inner(self) -> W {
        self.sink
    }

    /// Append one immutable layout block and return its relocatable occurrence.
    ///
    /// The body is one deterministically encoded GTS data value.
    /// # Errors
    /// Returns invalid grammar, capacity or a failed sink write.
    pub fn append_block(&mut self, body: &[u8]) -> Result<SnapshotLocation, SnapshotError> {
        self.append(SnapshotRole::Block, body)
    }

    /// Publish a portable signed segment for a locally certified derivation.
    /// The returned location names the authority frame within the segment.
    ///
    /// # Errors
    /// Propagates capacity, signature preparation, extent and sink failures.
    pub fn append_derivation(
        &mut self,
        certified: &CertifiedDerivation<'_>,
        key: SigningKeyRef<'_>,
    ) -> Result<SnapshotLocation, SnapshotError> {
        self.append_authority(certified, key, CertifiedDerivation::write_statement)
    }

    /// Publish a portable signed segment selecting a release of this history.
    /// The returned location names the authority frame within the segment.
    ///
    /// # Errors
    /// Propagates capacity, signature preparation, extent and sink failures.
    pub fn append_checkpoint(
        &mut self,
        checkpoint: &PublicCheckpoint,
        key: SigningKeyRef<'_>,
    ) -> Result<SnapshotLocation, SnapshotError> {
        self.append_authority(checkpoint, key, PublicCheckpoint::write_statement)
    }

    fn append_authority<T>(
        &mut self,
        statement: &T,
        key: SigningKeyRef<'_>,
        encode: impl FnOnce(&T, &[u8; 32], &mut Buffer) -> std::io::Result<()>,
    ) -> Result<SnapshotLocation, SnapshotError> {
        let predecessor = self.previous.ok_or(SegmentWriteError::IncompleteFrame)?;
        let header = opener();
        let frame = prepare_snapshot_authority(key, &header, self.max_decoded, |id, sink| {
            encode(statement, id, sink)
        })?;
        if frame.encoded > super::authority::MAX_AUTHORITY_FRAME {
            return Err(SnapshotError::Extent);
        }
        // Reuse a fresh writer's opener; an authority in an existing block run
        // starts a new segment so its signature survives independent relocation.
        let start = if predecessor == header {
            self.position
        } else {
            self.position
                .checked_add(HEADER.len() as u64)
                .ok_or(SnapshotError::Extent)?
        };
        let end = start
            .checked_add(frame.bytes.len() as u64)
            .ok_or(SnapshotError::Extent)?;
        self.previous = None;
        if start != self.position {
            self.sink.write_all(&HEADER)?;
        }
        self.sink.write_all(&frame.bytes)?;
        self.previous = Some(frame.commit);
        self.position = end;
        Ok(SnapshotLocation {
            digest: frame.digest,
            start,
            encoded: frame.encoded as u64,
            decoded: frame.decoded,
        })
    }

    fn append(
        &mut self,
        role: SnapshotRole,
        body: &[u8],
    ) -> Result<SnapshotLocation, SnapshotError> {
        let mut location = frame_location(self.position, body.len(), self.max_decoded)?;
        let len = usize::try_from(location.decoded).map_err(|_| SnapshotError::Capacity)?;
        let mut fields = Fields::new(body);
        fields.closed_value()?;
        fields.finish()?;
        let mut payload = Vec::new();
        payload.try_reserve_exact(len)?;
        payload.extend_from_slice(&[0x82, role as u8]);
        payload.extend_from_slice(body);
        let prev = self
            .previous
            .take()
            .ok_or(SegmentWriteError::IncompleteFrame)?;
        let (digest, id) = write_snapshot_frame(&mut self.sink, &prev, &payload)?;
        self.previous = Some(id);
        self.position += location.encoded; // The complete extent was admitted before writing.
        location.digest = digest;
        Ok(location)
    }

    /// Emit authenticated catalog pages, a separate publication segment and its EOF locator.
    ///
    /// Returns the sink and the new P5 publication identifier. An empty inventory is valid.
    /// # Errors
    /// Returns the first invalid address, storage refusal, signing or sink failure.
    pub fn publish(mut self, offers: &[SnapshotOffer]) -> Result<(W, [u8; 32]), SnapshotError> {
        let mut entries = Vec::new();
        entries.try_reserve_exact(offers.len().checked_mul(3).ok_or(SnapshotError::Capacity)?)?;
        let mut default: Option<&SnapshotOffer> = None;
        for offer in offers {
            let b = offer.binding;
            if b.manifest.decoded > PAGE {
                return Err(SnapshotError::Structure);
            }
            if default.is_none_or(|old| {
                offer.position > old.position
                    || (offer.position == old.position
                        && (b.variant.code(), preference(&b))
                            < (old.binding.variant.code(), preference(&old.binding)))
            }) {
                default = Some(offer);
            }
            for selector in [
                SnapshotSelector::State(b.variant, b.state),
                SnapshotSelector::Dataset(b.variant, offer.dataset),
                SnapshotSelector::Manifest(b.variant, b.manifest.digest),
            ] {
                entries.push((selector.key(), Target::Binding(b)));
            }
        }
        entries.sort_unstable_by(|(ka, a), (kb, b)| ka.cmp(kb).then_with(|| a.binding_order(b)));
        entries.dedup_by_key(|(key, _)| *key);
        // Size each page and the close at its actual offset before touching the sink.
        // All digests have fixed width, so the sizing pass never hashes or retains a page.
        let max_decoded = self.max_decoded;
        let planned = catalog_tree(&entries, self.position, |start, page| {
            frame_location(start, page.len(), max_decoded)
        })?;
        let next = planned.start + planned.encoded;
        let root_at = next
            .checked_add(HEADER.len() as u64)
            .ok_or(SnapshotError::Extent)?;
        let selected = default.map(|offer| offer.binding);
        let body = close_body(selected, planned, root_at)?;
        let root = frame_location(root_at, body.len(), max_decoded)?;
        // P10 QD-3 fixes the unsigned count-one commit at 114 bytes.
        const COMMIT: u64 = 114;
        let distance = HEADER.len() as u64 + root.encoded + COMMIT;
        if distance > CLOSE {
            return Err(SnapshotError::Extent);
        }
        next.checked_add(distance)
            .and_then(|at| at.checked_add(super::catalog::MARK))
            .ok_or(SnapshotError::Extent)?;

        let directory = catalog_tree(&entries, self.position, |_, page| self.append_block(page))?;
        let body = close_body(selected, directory, root_at)?;
        self.sink.write_all(&HEADER)?;
        self.position = root_at;
        self.previous = Some(opener());
        self.append(SnapshotRole::Root, &body)?;
        let head = self.previous.ok_or(SnapshotError::Identity)?;
        let mut range = Range::new(&opener());
        range.append(&head).map_err(|_| SnapshotError::Extent)?;
        let id = snapshot_commit(&mut self.sink, &head, &range)?;
        self.sink.write_all(&LOCATOR)?;
        self.sink.write_all(&distance.to_be_bytes())?;
        Ok((self.sink, id))
    }
}

fn frame_location(
    start: u64,
    body_size: usize,
    max_decoded: u64,
) -> Result<SnapshotLocation, SnapshotError> {
    let decoded = (body_size as u64)
        .checked_add(2)
        .ok_or(SnapshotError::Capacity)?;
    if decoded > max_decoded {
        return Err(SnapshotError::Capacity);
    }
    // Plain snapshot envelope: 9 fixed header/flag/empty bytes plus two 34-byte
    // digest fields. The decoded length and byte-string head grow at the same widths.
    let encoded = decoded
        .checked_add(77 + 2 * head::head_len(decoded) as u64)
        .ok_or(SnapshotError::Extent)?;
    start.checked_add(encoded).ok_or(SnapshotError::Extent)?;
    Ok(SnapshotLocation {
        digest: [0; 32],
        start,
        encoded,
        decoded,
    })
}

fn close_body(
    default: Option<SnapshotBinding>,
    directory: SnapshotLocation,
    root_at: u64,
) -> Result<Vec<u8>, SnapshotError> {
    let mut body = Vec::new();
    body.try_reserve_exact(CLOSE as usize)?;
    body.extend_from_slice(&[0x83, 1]);
    write_option(&mut body, default, |out, binding| {
        write_binding(out, binding, root_at)
    })?;
    directory.write_relative(&mut body, root_at)?;
    Ok(body)
}

fn catalog_tree(
    leaves: &[([u8; 34], Target)],
    mut position: u64,
    mut emit: impl FnMut(u64, &[u8]) -> Result<SnapshotLocation, SnapshotError>,
) -> Result<SnapshotLocation, SnapshotError> {
    let mut interior = Vec::new();
    let mut height = 0;
    let mut page = Vec::new();
    page.try_reserve_exact(PAGE as usize)?;
    loop {
        let level = if height == 0 { leaves } else { &interior };
        let count = level.len().div_ceil(FANOUT).max(1);
        let mut parents = Vec::new();
        parents.try_reserve_exact(count)?;
        for group in 0..count {
            let entries = &level[group * FANOUT..level.len().min((group + 1) * FANOUT)];
            page.clear();
            head::write_head(&mut page, head::ARRAY, 3)?;
            head::write_text(&mut page, "catalog")?;
            head::write_head(&mut page, head::UNSIGNED, height)?;
            head::write_head(&mut page, head::ARRAY, entries.len() as u64)?;
            for (key, child) in entries {
                page.push(0x82);
                head::write_bytes(&mut page, key)?;
                match *child {
                    Target::Binding(b) => write_binding(&mut page, b, position)?,
                    Target::Location(loc) => loc.write_relative(&mut page, position)?,
                }
            }
            let loc = emit(position, &page)?;
            position = loc.start + loc.encoded;
            if loc.encoded > PAGE {
                return Err(SnapshotError::Structure);
            }
            if count == 1 {
                return Ok(loc);
            }
            parents.push((entries[0].0, Target::Location(loc)));
        }
        interior = parents;
        height += 1;
    }
}

#[derive(Clone, Copy)]
enum Target {
    Binding(SnapshotBinding),
    Location(SnapshotLocation),
}

impl Target {
    fn binding_order(&self, other: &Self) -> std::cmp::Ordering {
        match (self, other) {
            (Self::Binding(a), Self::Binding(b)) => preference(a).cmp(&preference(b)),
            _ => std::cmp::Ordering::Equal,
        }
    }
}

fn preference(
    binding: &SnapshotBinding,
) -> (
    [u8; 32],
    [u8; 32],
    u64,
    u64,
    u64,
    bool,
    Option<SnapshotLocation>,
) {
    let m = binding.manifest;
    (
        m.digest,
        binding.state,
        m.start,
        m.encoded,
        m.decoded,
        binding.authority.is_none(),
        binding.authority,
    )
}

impl SnapshotLocation {
    /// Encode the native four-field location relative to the referencing frame's first byte.
    ///
    /// # Errors
    /// Rejects overlapping, forward or empty extents before producing an address.
    pub fn write_relative(self, out: &mut impl Write, parent: u64) -> Result<(), SnapshotError> {
        let back = parent
            .checked_sub(self.start)
            .ok_or(SnapshotError::Extent)?;
        if self.encoded == 0 || self.encoded > back {
            return Err(SnapshotError::Extent);
        }
        head::write_head(out, head::ARRAY, 4)?;
        head::write_bytes(out, &self.digest)?;
        for n in [back, self.encoded, self.decoded] {
            head::write_head(out, head::UNSIGNED, n)?;
        }
        Ok(())
    }
}

fn write_binding(
    out: &mut Vec<u8>,
    binding: SnapshotBinding,
    parent: u64,
) -> Result<(), SnapshotError> {
    out.push(0x84);
    head::write_bytes(out, &binding.state)?;
    out.push(binding.variant.code());
    binding.manifest.write_relative(out, parent)?;
    write_option(out, binding.authority, |out, loc| {
        loc.write_relative(out, parent)
    })
}
