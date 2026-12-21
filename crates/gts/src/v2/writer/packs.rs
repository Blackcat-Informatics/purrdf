// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::io::{self, Write};
use std::num::NonZeroUsize;

use purrdf_lex::cbor::head;

use crate::v2::fields::push;
use crate::v2::rdf::unit_digest;
use crate::v2::{BlobEntry, FrameType, ValueName};
use crate::{FastMap, FastSet};

use super::blob::{RecipeKind, cut, recipe_content, recipe_payload};
use super::{Buffer, Digest, SegmentWriteError, SegmentWriter, write_option};

// P4 §7 cuts packs by the aggregate length of their bodies.
const PACK_BYTES: usize = 16_777_216;

#[derive(Clone, Copy)]
enum Member {
    Chunk(Digest),
    Blob(Digest),
    Recipe(ValueName, u64),
    Value(ValueName, u64),
}

#[derive(Default)]
struct Pack {
    directory: Buffer,
    bodies: Buffer,
    count: usize,
    unit_bytes: u64,
    units: Vec<(Digest, usize)>,
    /// The body bytes a pack may hold before `add` cuts it.
    limit: usize,
}

impl Pack {
    /// A pack cut at the canonical bound.
    fn canonical() -> Self {
        Self {
            limit: PACK_BYTES,
            ..Self::default()
        }
    }

    /// A pack that is never cut by `add`; its caller bounds its size.
    fn unbounded() -> Self {
        Self {
            limit: usize::MAX,
            ..Self::default()
        }
    }

    fn add<W: Write>(
        &mut self,
        writer: &mut SegmentWriter<W>,
        member: Member,
        media: Option<&str>,
        bytes: &[u8],
    ) -> Result<(), SegmentWriteError> {
        if self.bodies.0.len().saturating_add(bytes.len()) > self.limit {
            self.flush(writer)?;
        }
        self.describe(member, media, bytes.len())?;
        self.bodies.write_all(bytes)?;
        Ok(())
    }

    fn describe(
        &mut self,
        member: Member,
        media: Option<&str>,
        length: usize,
    ) -> Result<(), SegmentWriteError> {
        let directory = &mut self.directory;
        head::write_head(directory, head::ARRAY, 3)?;
        let kind = match member {
            Member::Chunk(_) => 1,
            Member::Blob(_) => 2,
            Member::Recipe(..) => 3,
            Member::Value(..) => 4,
        };
        head::write_head(directory, head::UNSIGNED, kind)?;
        match member {
            Member::Chunk(digest) | Member::Blob(digest) => {
                let blob = matches!(member, Member::Blob(_));
                head::write_head(directory, head::ARRAY, if blob { 2 } else { 1 })?;
                head::write_bytes(directory, &digest)?;
                if blob {
                    write_option(directory, media, head::write_text)?;
                }
                self.unit_bytes += length as u64;
                push(&mut self.units, (digest, self.count)).map_err(io::Error::other)?;
            }
            Member::Recipe(name, count) => {
                recipe_content(directory, name, RecipeKind::Blob(media), count)?;
            }
            Member::Value(name, count) => {
                recipe_content(directory, name, RecipeKind::Value, count)?;
            }
        }
        head::write_head(directory, head::UNSIGNED, length as u64)?;
        self.count += 1;
        Ok(())
    }

    fn payload(&self, bodies: &[u8]) -> io::Result<Buffer> {
        let mut payload = Buffer::default();
        head::write_head(&mut payload, head::ARRAY, 2)?;
        head::write_head(&mut payload, head::ARRAY, self.count as u64)?;
        payload.write_all(&self.directory.0)?;
        head::write_bytes(&mut payload, bodies)?;
        Ok(payload)
    }

    fn flush<W: Write>(&mut self, writer: &mut SegmentWriter<W>) -> Result<(), SegmentWriteError> {
        if self.count == 0 {
            return Ok(());
        }
        let payload = self.payload(&self.bodies.0)?;
        let position = writer.range.count().get() - 1;
        writer.append(FrameType::Pack, &payload.0, |output| {
            head::write_head(output, head::ARRAY, 2)?;
            head::write_head(output, head::UNSIGNED, self.count as u64)?;
            head::write_head(output, head::UNSIGNED, self.unit_bytes)
        })?;
        if let Some(index) = &mut writer.index {
            for (digest, member) in self.units.drain(..) {
                if let Err(error) = index.content.record_unit(digest, position, member) {
                    // The frame is already written, so closing could now
                    // publish an incomplete member directory.
                    writer.head = None;
                    return Err(io::Error::other(error).into());
                }
            }
        }
        self.directory.0.clear();
        self.bodies.0.clear();
        self.count = 0;
        self.unit_bytes = 0;
        Ok(())
    }
}

pub(super) fn private_blob(bytes: &[u8]) -> Result<(Digest, Buffer), SegmentWriteError> {
    let digest = unit_digest(bytes);
    let mut pack = Pack::unbounded();
    pack.describe(Member::Blob(digest), None, bytes.len())?;
    Ok((digest, pack.payload(bytes)?))
}

fn emit_unit<W: Write>(
    writer: &mut SegmentWriter<W>,
    pack: &mut Pack,
    emitted: &mut FastSet<Digest>,
    single_units: &FastMap<Digest, Option<&str>>,
    name: ValueName,
    bytes: &[u8],
) -> Result<(), SegmentWriteError> {
    if !emitted.contains(&name.digest) {
        emitted.try_reserve(1).map_err(io::Error::other)?;
        emitted.insert(name.digest);
        match single_units.get(&name.digest) {
            Some(&media) => pack.add(writer, Member::Blob(name.digest), media, bytes)?,
            None => pack.add(writer, Member::Chunk(name.digest), None, bytes)?,
        }
    }
    Ok(())
}

fn emit_units<W: Write>(
    writer: &mut SegmentWriter<W>,
    pack: &mut Pack,
    emitted: &mut FastSet<Digest>,
    single_units: &FastMap<Digest, Option<&str>>,
    mut bytes: &[u8],
) -> Result<Vec<ValueName>, SegmentWriteError> {
    let mut parts = Vec::new();
    while !bytes.is_empty() {
        let (part, rest) = bytes.split_at(cut(bytes));
        let name = ValueName::of(part);
        push(&mut parts, name).map_err(io::Error::other)?;
        emit_unit(writer, pack, emitted, single_units, name, part)?;
        bytes = rest;
    }
    Ok(parts)
}

pub(super) fn write_values<W: Write>(
    writer: &mut SegmentWriter<W>,
    values: &mut [(ValueName, &[u8])],
) -> Result<(), SegmentWriteError> {
    values.sort_unstable_by_key(|(name, _)| name.digest);
    let mut pack = Pack::canonical();
    let mut emitted = FastSet::default();
    let single_units = FastMap::default();
    for group in values.chunk_by(|a, b| a.0.digest == b.0.digest) {
        let (name, bytes) = group[0];
        let parts = emit_units(writer, &mut pack, &mut emitted, &single_units, bytes)?;
        let count = parts.len() as u64;
        let recipe = recipe_payload(parts.into_iter())?;
        pack.add(writer, Member::Value(name, count), None, &recipe.0)?;
    }
    pack.flush(writer)
}

pub(super) fn write_blobs<W: Write>(
    writer: &mut SegmentWriter<W>,
    blobs: &[(&BlobEntry<'_>, Option<&[u8]>)],
) -> Result<(), SegmentWriteError> {
    let mut pack = Pack::canonical();
    let mut emitted = FastSet::default();
    let mut single_units = FastMap::default();
    for &(entry, bytes) in blobs {
        if let Some(bytes) = bytes
            && cut(bytes) == bytes.len()
        {
            single_units.try_reserve(1).map_err(io::Error::other)?;
            single_units.insert(entry.name.digest, least_media(entry));
        }
    }
    for &(entry, bytes) in blobs {
        let Some(bytes) = bytes else {
            continue;
        };
        if single_units.contains_key(&entry.name.digest) {
            emit_unit(
                writer,
                &mut pack,
                &mut emitted,
                &single_units,
                entry.name,
                bytes,
            )?;
        } else {
            let parts = emit_units(writer, &mut pack, &mut emitted, &single_units, bytes)?;
            let count = parts.len() as u64;
            let recipe = recipe_payload(parts.into_iter())?;
            pack.add(
                writer,
                Member::Recipe(entry.name, count),
                least_media(entry),
                &recipe.0,
            )?;
        }
    }
    pack.flush(writer)?;
    for &(entry, bytes) in blobs {
        if entry.media_types.is_empty() && bytes.is_none() {
            writer.add_external_blob(entry.name, None)?;
        }
        for media in entry.media_types.iter().skip(usize::from(bytes.is_some())) {
            writer.add_external_blob(entry.name, Some(media))?;
        }
    }
    Ok(())
}

fn least_media<'a>(entry: &'a BlobEntry<'_>) -> Option<&'a str> {
    entry.media_types.first().map(AsRef::as_ref)
}

/// One unit of a pack written by [`SegmentWriter::add_pack`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackMember<'a> {
    /// A content unit. The pack holds its bytes and no declaration names it,
    /// so a reader reaches it only by its unit digest: a whole read reports it
    /// as an unreferenced unit at information level, and a forward or
    /// positioned read emits it with its digest.
    Chunk(&'a [u8]),
    /// A blob unit. The pack's directory declares it with its media type, so
    /// a whole read adds it to the graph's verified blobs with that label.
    Blob {
        /// The unit's bytes.
        bytes: &'a [u8],
        /// An opaque media type label, stored as supplied.
        media_type: Option<&'a str>,
    },
}

/// The frame a [`SegmentWriter::add_pack`] call appended.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct PackWritten {
    /// The unit digest of each member, in the order supplied. The writer keeps
    /// no map from digest to frame; a caller that reads members back by
    /// digest keeps this list with [`Self::offset`].
    pub members: Vec<Digest>,
    /// Ordinary frame position within the segment, for indexes over this pack.
    pub position: u64,
    /// Byte offset of the pack frame, with the origin of [`SegmentWriter::position`].
    pub offset: u64,
    /// Encoded length of the pack frame in bytes, excluding any parity frame
    /// or cadence commit the same call wrote after it.
    pub length: u64,
}

impl<W: Write> SegmentWriter<W> {
    /// Append one pack holding `members` in the order given.
    ///
    /// `target_size` bounds the sum of member body bytes. Member labels,
    /// digests and the directory add to the in-memory and encoded sizes.
    /// A segment written by this operation uses caller-directed pack boundaries.
    ///
    /// # Errors
    /// Returns [`SegmentWriteError::EmptyPack`] for no members,
    /// [`SegmentWriteError::EmptyPackChunk`] for a chunk with no bytes,
    /// [`SegmentWriteError::PackTooLarge`] when the member bytes exceed
    /// `target_size`, and [`SegmentWriteError::IncompleteFrame`] after a failed
    /// write. Input refusals leave the sink unchanged. A sink failure can leave
    /// a partial frame. Failure to record an already written pack leaves the
    /// writer unusable for appending or closing.
    pub fn add_pack(
        &mut self,
        members: &[PackMember<'_>],
        target_size: NonZeroUsize,
    ) -> Result<PackWritten, SegmentWriteError> {
        if members.is_empty() {
            return Err(SegmentWriteError::EmptyPack);
        }
        if self.head.is_none() {
            return Err(SegmentWriteError::IncompleteFrame);
        }
        if let Some(member) = members
            .iter()
            .position(|member| matches!(member, PackMember::Chunk(bytes) if bytes.is_empty()))
        {
            return Err(SegmentWriteError::EmptyPackChunk { member });
        }
        // A saturated total still exceeds every target, so the refusal holds.
        let required = members.iter().fold(0_u64, |sum, member| {
            sum.saturating_add(member_bytes(member).len() as u64)
        });
        // INVARIANT: a usize target fits in u64 on every supported target.
        let target = target_size.get() as u64;
        if required > target {
            return Err(SegmentWriteError::PackTooLarge { required, target });
        }
        let offset = self.position();
        let position = self.range.count().get() - 1;
        let mut pack = Pack::unbounded();
        let mut digests = Vec::new();
        digests
            .try_reserve_exact(members.len())
            .map_err(io::Error::other)?;
        for member in members {
            let bytes = member_bytes(member);
            let digest = unit_digest(bytes);
            let (kind, media) = match *member {
                PackMember::Chunk(_) => (Member::Chunk(digest), None),
                PackMember::Blob { media_type, .. } => (Member::Blob(digest), media_type),
            };
            pack.add(self, kind, media, bytes)?;
            digests.push(digest);
        }
        // The pack is the first frame this call writes, so it starts at
        // `offset`; parity frames and a cadence commit may follow it.
        pack.flush(self)?;
        Ok(PackWritten {
            members: digests,
            position,
            offset,
            length: self.positions.last_pack_length(),
        })
    }
}

fn member_bytes<'a>(member: &PackMember<'a>) -> &'a [u8] {
    match *member {
        PackMember::Chunk(bytes) | PackMember::Blob { bytes, .. } => bytes,
    }
}
