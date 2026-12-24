// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::io::{self, Read, Write};
use std::num::NonZeroUsize;
use std::sync::OnceLock;

use purrdf_hash::blake3::Hasher;
use purrdf_lex::cbor::head;

use crate::v2::rdf::UNIT_CONTEXT;

use super::{
    Buffer, FrameType, RangeFull, SegmentWriteError, SegmentWriter, ValueName, write_option,
};

const WINDOW: usize = 64;
const MIN_CHUNK: usize = 16_384;
const AVERAGE_CHUNK: usize = 65_536;
const MAX_CHUNK: usize = 262_144;
const STRICT_MASK_LIMIT: u64 = 1 << 46;
const LOOSE_MASK_LIMIT: u64 = 1 << 50;

static GEAR_TABLE: OnceLock<[u64; 256]> = OnceLock::new();

#[derive(Clone, Copy)]
pub(super) enum RecipeKind<'a> {
    Blob(Option<&'a str>),
    Value,
}

impl<W: Write> SegmentWriter<W> {
    /// Append a blob chunked by the generation 2 cut rule.
    ///
    /// A blob with at most one unit is stored whole. Otherwise the writer
    /// emits the units before their recipe.
    ///
    /// # Errors
    /// Returns an allocation, range or sink error.
    pub fn add_chunked_blob(
        &mut self,
        bytes: &[u8],
        media_type: Option<&str>,
    ) -> Result<ValueName, SegmentWriteError> {
        let first = cut(bytes);
        if first == bytes.len() {
            let digest = self.add_blob(bytes, media_type)?;
            return Ok(ValueName {
                digest,
                length: bytes.len() as u64,
            });
        }
        self.write_recipe(bytes, first, FrameType::Recipe, media_type)
    }

    /// Append a blob of the declared length from a source ending at its boundary.
    ///
    /// Uses the same cut rule and encoding as [`Self::add_chunked_blob`].
    /// Source lookahead is at most 256 KiB. Recipe storage is bounded by
    /// `max_chunks`. For a multi-unit blob, each decided chunk reaches the
    /// sink before the next source read. If the remaining declared bytes need
    /// more chunks than the recipe can hold, the writer stops at that cut.
    /// An empty blob uses the whole-blob encoding.
    ///
    /// # Errors
    /// Returns a source error for a short, long or failed input, or a chunk
    /// capacity, allocation, range or sink error. Once a chunk has been
    /// appended, any failure prevents further appends to this segment. A
    /// closable writer refuses a blob longer than 256 KiB with
    /// [`SegmentWriteError::UncoveredContent`] before reading the source; a
    /// shorter blob that cuts into several chunks is refused after the first
    /// chunk is read, before any frame is written.
    pub fn add_chunked_blob_from_reader(
        &mut self,
        mut reader: impl Read,
        length: u64,
        max_chunks: NonZeroUsize,
        media_type: Option<&str>,
    ) -> Result<ValueName, SegmentWriteError> {
        self.ensure_open()?;
        if length > MAX_CHUNK as u64
            && let Some(retained) = self.retained()
        {
            // Such a blob always needs chunk frames, so refuse before reading.
            retained.admit(FrameType::Chunk)?;
        }
        if self.head.is_none() {
            return Err(SegmentWriteError::IncompleteFrame);
        }
        let limit = max_chunks.get();
        check_chunk_capacity(length, 0, limit)?;
        let start = self.range.count();
        let result = self.write_reader_blob(&mut reader, length, limit, media_type);
        if result.is_err() && self.range.count() != start {
            self.head = None;
        }
        result
    }

    fn write_reader_blob(
        &mut self,
        reader: &mut impl Read,
        length: u64,
        limit: usize,
        media_type: Option<&str>,
    ) -> Result<ValueName, SegmentWriteError> {
        let capacity = length.min(MAX_CHUNK as u64) as usize;
        let mut buffer = Vec::new();
        buffer
            .try_reserve_exact(capacity)
            .map_err(io::Error::other)?;
        buffer.resize(capacity, 0);
        let mut source = ChunkSource {
            buffer,
            start: 0,
            end: 0,
            remaining: length,
        };
        let mut chunk = if length <= MIN_CHUNK as u64 {
            reader
                .read_exact(&mut source.buffer)
                .map_err(SegmentWriteError::BlobSource)?;
            &source.buffer[..]
        } else {
            source
                .next_chunk(reader)
                .map_err(SegmentWriteError::BlobSource)?
        };
        if chunk.len() as u64 == length {
            require_source_end(reader)?;
            let digest = self.add_blob(chunk, media_type)?;
            return Ok(ValueName { digest, length });
        }
        let mut parts = Vec::new();
        let mut hasher = Hasher::new_derive_key(UNIT_CONTEXT);
        loop {
            let name = ValueName::of(chunk);
            parts.try_reserve(1).map_err(io::Error::other)?;
            parts.push(name);
            hasher.update(chunk);
            self.append_chunk(chunk, &name.digest)?;
            if source.remaining == 0 {
                break;
            }
            check_chunk_capacity(source.remaining, parts.len(), limit)?;
            chunk = source
                .next_chunk(reader)
                .map_err(SegmentWriteError::BlobSource)?;
        }
        require_source_end(reader)?;
        let name = ValueName {
            digest: *hasher.finalize().as_bytes(),
            length,
        };
        let payload = recipe_payload(parts.iter().copied())?;
        let recipe = RecipeKind::Blob(media_type);
        self.append(FrameType::Recipe, &payload.0, |output| {
            recipe_content(output, name, recipe, parts.len() as u64)
        })?;
        Ok(name)
    }

    /// Append a nonempty value and return the name a term can reference.
    ///
    /// The value's units precede its declaration in the segment.
    ///
    /// # Errors
    /// Returns an empty-value, allocation, range or sink error.
    pub fn add_value(&mut self, bytes: &[u8]) -> Result<ValueName, SegmentWriteError> {
        if bytes.is_empty() {
            return Err(SegmentWriteError::EmptyValue);
        }
        self.write_recipe(bytes, cut(bytes), FrameType::Value, None)
    }

    fn write_recipe(
        &mut self,
        bytes: &[u8],
        first: usize,
        kind: FrameType,
        media_type: Option<&str>,
    ) -> Result<ValueName, SegmentWriteError> {
        if self.head.is_none() {
            return Err(SegmentWriteError::IncompleteFrame);
        }
        let mut parts = Vec::new();
        let mut remaining = bytes;
        let mut length = first;
        while !remaining.is_empty() {
            let (unit, rest) = remaining.split_at(length);
            parts.try_reserve(1).map_err(io::Error::other)?;
            parts.push((ValueName::of(unit), unit));
            remaining = rest;
            length = cut(remaining);
        }
        let count = parts.len() as u64;
        if u128::from(self.range.count().get()) + u128::from(count) + 1 > u128::from(u64::MAX) {
            return Err(SegmentWriteError::RangeFull(RangeFull));
        }
        let payload = recipe_payload(parts.iter().map(|&(part, _)| part))?;
        for (part, unit) in parts {
            self.append_chunk(unit, &part.digest)?;
        }
        let name = ValueName::of(bytes);
        let recipe = if kind == FrameType::Recipe {
            RecipeKind::Blob(media_type)
        } else {
            RecipeKind::Value
        };
        self.append(kind, &payload.0, |output| {
            recipe_content(output, name, recipe, count)
        })?;
        Ok(name)
    }
}

fn check_chunk_capacity(
    remaining: u64,
    emitted: usize,
    limit: usize,
) -> Result<(), SegmentWriteError> {
    let minimum = remaining.div_ceil(MAX_CHUNK as u64);
    if u128::from(minimum) > (limit - emitted) as u128 {
        return Err(SegmentWriteError::BlobChunkLimit(limit));
    }
    Ok(())
}

/// Keep complete units in place until the next one needs space at the end.
struct ChunkSource {
    buffer: Vec<u8>,
    start: usize,
    end: usize,
    remaining: u64,
}

impl ChunkSource {
    fn next_chunk(&mut self, reader: &mut impl Read) -> io::Result<&[u8]> {
        let limit = self.remaining.min(MAX_CHUNK as u64) as usize;
        let mut scan = ChunkScan::new();
        let gear = gear_table();
        loop {
            let capacity = limit.min(self.buffer.len() - self.start);
            let window = &mut self.buffer[self.start..][..capacity];
            let mut filled = self.end - self.start;
            // No cut can precede MIN_CHUNK. A fragmented source can supply
            // all the bytes up to that point before we inspect its fingerprint.
            let minimum = MIN_CHUNK.min(capacity);
            if filled < minimum {
                filled += read_some(reader, &mut window[filled..])?;
                if filled < minimum {
                    reader.read_exact(&mut window[filled..minimum])?;
                    filled = minimum;
                }
            }
            loop {
                let width = scan
                    .mask_cut(&window[..filled], limit, gear)
                    .unwrap_or(limit);
                if width <= filled {
                    let start = self.start;
                    self.end = start + filled;
                    self.start += width;
                    self.remaining -= width as u64;
                    return Ok(&self.buffer[start..self.start]);
                }
                if filled == capacity {
                    break;
                }
                filled += read_some(reader, &mut window[filled..])?;
            }
            self.buffer.copy_within(self.start..self.start + filled, 0);
            self.start = 0;
            self.end = filled;
        }
    }
}

fn read_some(reader: &mut impl Read, destination: &mut [u8]) -> io::Result<usize> {
    loop {
        match reader.read(destination) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            result => return result,
        }
    }
}

fn require_source_end(source: &mut impl Read) -> Result<(), SegmentWriteError> {
    loop {
        match source.read(&mut [0; 1]) {
            Ok(0) => return Ok(()),
            Ok(_) => {
                return Err(SegmentWriteError::BlobSource(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "blob source exceeds its declared length",
                )));
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(SegmentWriteError::BlobSource(error)),
        }
    }
}

pub(super) fn recipe_payload(
    parts: impl ExactSizeIterator<Item = ValueName>,
) -> io::Result<Buffer> {
    let count = parts.len();
    let mut payload = Buffer::default();
    // A CBOR head needs at most nine bytes. Each entry needs one byte for
    // the array, 34 for the digest and up to nine for the length.
    payload
        .0
        .try_reserve_exact(count.saturating_mul(44).saturating_add(9))
        .map_err(io::Error::other)?;
    head::write_head(&mut payload, head::ARRAY, count as u64)?;
    for part in parts {
        head::write_head(&mut payload, head::ARRAY, 2)?;
        head::write_bytes(&mut payload, &part.digest)?;
        head::write_head(&mut payload, head::UNSIGNED, part.length)?;
    }
    Ok(payload)
}

pub(super) fn recipe_content(
    output: &mut impl Write,
    name: ValueName,
    kind: RecipeKind<'_>,
    count: u64,
) -> io::Result<()> {
    head::write_head(
        output,
        head::ARRAY,
        if matches!(kind, RecipeKind::Blob(_)) {
            4
        } else {
            3
        },
    )?;
    head::write_bytes(output, &name.digest)?;
    head::write_head(output, head::UNSIGNED, name.length)?;
    if let RecipeKind::Blob(media) = kind {
        write_option(output, media, head::write_text)?;
    }
    head::write_head(output, head::UNSIGNED, count)
}

pub(in crate::v2) fn gear_table() -> &'static [u64; 256] {
    GEAR_TABLE.get_or_init(|| {
        let mut xof = Hasher::new_derive_key("gts2 gear table").finalize_xof();
        core::array::from_fn(|_| {
            let mut word = [0; 8];
            xof.fill(&mut word);
            u64::from_be_bytes(word)
        })
    })
}

struct ChunkScan {
    scanned: usize,
    fingerprint: u64,
}

impl ChunkScan {
    const fn new() -> Self {
        Self {
            scanned: MIN_CHUNK - WINDOW,
            fingerprint: 0,
        }
    }

    /// Inspect the newly available bytes of one unit. A source read boundary
    /// is a candidate just like any other byte unless it is the declared end.
    #[inline]
    fn mask_cut(&mut self, bytes: &[u8], limit: usize, gear: &[u64; 256]) -> Option<usize> {
        let start = self.scanned;
        let end = bytes.len().min(limit.saturating_sub(1));
        if start < end {
            for (index, &byte) in bytes[start..end].iter().enumerate() {
                self.fingerprint = (self.fingerprint << 1).wrapping_add(gear[usize::from(byte)]);
                let length = start + index + 1;
                let mask_limit = if length < AVERAGE_CHUNK {
                    STRICT_MASK_LIMIT
                } else {
                    LOOSE_MASK_LIMIT
                };
                if length >= MIN_CHUNK && self.fingerprint < mask_limit {
                    return Some(length);
                }
            }
            self.scanned = end;
        }
        None
    }
}

pub(in crate::v2) fn cut(bytes: &[u8]) -> usize {
    if bytes.len() <= MIN_CHUNK {
        return bytes.len();
    }
    let limit = bytes.len().min(MAX_CHUNK);
    ChunkScan::new()
        .mask_cut(bytes, limit, gear_table())
        .unwrap_or(limit)
}

// Negative control for P4 §2.3. Keep the real register and masks, but
// accept a hit only after the second candidate byte of a pair.
#[cfg(test)]
pub(in crate::v2) fn paired_cut(bytes: &[u8]) -> usize {
    let limit = bytes.len().min(MAX_CHUNK);
    let mut scan = ChunkScan::new();
    while let Some(length) = scan.mask_cut(bytes, limit, gear_table()) {
        if !(length - MIN_CHUNK).is_multiple_of(2) {
            return length;
        }
        scan.scanned = length;
    }
    limit
}
