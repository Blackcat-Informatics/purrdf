// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! A set of GTS v2 segment files queried as one lazily materialized dataset. The
//! contract is on [`SegmentSetIndex`], the public entry point.

use core::fmt;
use std::borrow::Cow;
use std::sync::Arc;

use purrdf_core::{
    GlobalDictionary, PageFault, PageGeneration, PageId, PageMaterialization, PagePart,
    PageProvider, PagedDataset, PagedFreezeError, PartsCodecError,
};
use purrdf_gts::v2::{ReadCapacity, SignatureInputs};
use purrdf_hash::Domain;
use purrdf_hash::blake3;

use super::generation_two::{GtsV2DatasetError, read_scoped_rdf_dataset};

const MAGIC: &[u8; 8] = b"PRDFSSET";
const VERSION: u8 = 1;
const IDENTITY: Domain = Domain::new(b"purrdf-rdf/gts-segment-set/v1");
const TRAILER: usize = 32;

/// The bytes of segment files, by position in the set.
///
/// A source is consulted only when a query touches a segment. It is shared across
/// query operations and so is `Send + Sync`. A failure is reported as the error and
/// becomes a typed provider fault; nothing here retries or substitutes.
pub trait SegmentSource: Send + Sync {
    /// The complete bytes of segment `ordinal`, in the order the segments were
    /// added to the index.
    ///
    /// # Errors
    /// Returns the failure to produce the bytes, such as a missing or unreadable
    /// file.
    fn segment(
        &self,
        ordinal: u64,
    ) -> Result<Cow<'_, [u8]>, Box<dyn std::error::Error + Send + Sync>>;
}

/// Segments held in memory, addressed by position.
impl SegmentSource for Vec<Vec<u8>> {
    fn segment(
        &self,
        ordinal: u64,
    ) -> Result<Cow<'_, [u8]>, Box<dyn std::error::Error + Send + Sync>> {
        usize::try_from(ordinal)
            .ok()
            .and_then(|index| self.get(index))
            .map(|bytes| Cow::Borrowed(bytes.as_slice()))
            .ok_or_else(|| format!("segment {ordinal} is not in the set").into())
    }
}

/// A set index could not be built, persisted, read or opened.
#[derive(Debug)]
#[non_exhaustive]
pub enum SegmentSetError {
    /// A segment could not be read as complete generation 2 RDF.
    Read(Box<GtsV2DatasetError>),
    /// A segment's metadata could not be sealed.
    Seal(PagedFreezeError),
    /// The persisted index is truncated or inconsistent.
    Codec(PartsCodecError),
    /// The persisted index is not a segment set index of a supported version, or
    /// its checksum disagrees with its content.
    Format(&'static str),
    /// The set does not fit its counters.
    Capacity,
}

impl fmt::Display for SegmentSetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(cause) => write!(f, "segment is not readable generation 2 RDF: {cause}"),
            Self::Seal(cause) => write!(f, "segment metadata cannot be sealed: {cause}"),
            Self::Codec(cause) => cause.fmt(f),
            Self::Format(reason) => write!(f, "segment set index refused: {reason}"),
            Self::Capacity => f.write_str("segment set exceeds its counters"),
        }
    }
}

impl std::error::Error for SegmentSetError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Read(cause) => Some(&**cause),
            Self::Seal(cause) => Some(cause),
            Self::Codec(cause) => Some(cause),
            Self::Format(_) | Self::Capacity => None,
        }
    }
}

impl From<GtsV2DatasetError> for SegmentSetError {
    fn from(cause: GtsV2DatasetError) -> Self {
        Self::Read(Box::new(cause))
    }
}

purrdf_lex::variant_from!(SegmentSetError {
    Seal(PagedFreezeError),
    Codec(PartsCodecError),
});

/// What the index records about one segment file.
#[derive(Debug, Clone)]
struct Entry {
    digest: [u8; 32],
    byte_len: u64,
    scopes: u64,
    part: PagePart,
}

/// The persisted dictionary, translations and summaries of a set of segments.
///
/// Each segment file is a page of a [`PagedDataset`]. The index is built while
/// the segments are closed: [`push_segment`](Self::push_segment) decodes a segment
/// once, folds its terms into the set's shared dictionary and seals its
/// translation and summary. [`encode`](Self::encode) persists the result beside
/// the segments. [`open`](Self::open) installs it with
/// [`PagedDataset::from_parts`], which reads no segment body: the index supplies
/// the dictionary, every translation and every summary, and a segment is fetched
/// and decoded only when a query's patterns are admitted by its summary.
///
/// # Contract
///
/// - The segments are quad-disjoint: no quad, reifier binding or annotation
///   occurs in two segments. Rolled, time-partitioned files satisfy this by
///   construction. The set skips the overlap ledger a general seal keeps, so an
///   overlap is not detected and is answered once per segment holding it.
/// - Blank nodes belong to their file. Two segments never share a blank node,
///   even when their wire labels are equal.
/// - Each segment is read as an unauthenticated generation 2 file, as
///   [`read_gts_dataset`](super::read_gts_dataset) reads one, and must be
///   complete. A segment is bound to the index by its length and BLAKE3 digest,
///   so a changed segment is refused when it is fetched.
/// - Opening costs the decode of the index, proportional to its bytes. It never
///   reads or hashes a segment.
/// - Evaluation goes through [`PagedDataset::query_view`] and an evaluator's
///   fallible view entry point; a segment that cannot be produced is a typed
///   failure of the operation, never an absent fact.
#[derive(Debug, Clone)]
pub struct SegmentSetIndex {
    dictionary: GlobalDictionary,
    entries: Vec<Entry>,
    scopes: u64,
}

impl Default for SegmentSetIndex {
    fn default() -> Self {
        Self::new()
    }
}

impl SegmentSetIndex {
    /// An index of no segments.
    #[must_use]
    pub fn new() -> Self {
        Self {
            dictionary: GlobalDictionary::new(),
            entries: Vec::new(),
            scopes: 0,
        }
    }

    /// The number of segments.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the index holds no segment.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Decode a closed segment once and append it as the next page.
    ///
    /// The segment's terms are folded into the set's dictionary by value, so equal
    /// terms in different segments share one id. On failure no segment is added;
    /// the dictionary may keep terms no segment refers to, which no query observes.
    ///
    /// # Errors
    /// [`SegmentSetError::Read`] when the bytes are not complete generation 2 RDF
    /// within `capacity`, and [`SegmentSetError::Seal`] when its metadata cannot be
    /// sealed.
    pub fn push_segment(
        &mut self,
        bytes: &[u8],
        capacity: ReadCapacity,
    ) -> Result<(), SegmentSetError> {
        let (dataset, scopes) =
            read_scoped_rdf_dataset(bytes, capacity, &SignatureInputs::default(), self.scopes)?;
        let next_scopes = self
            .scopes
            .checked_add(scopes)
            .ok_or(SegmentSetError::Capacity)?;
        let byte_len = u64::try_from(bytes.len()).map_err(|_| SegmentSetError::Capacity)?;
        let page =
            PageId(u64::try_from(self.entries.len()).map_err(|_| SegmentSetError::Capacity)?);
        let part = PagePart::seal(page, &dataset, &mut self.dictionary, byte_len)?;
        self.scopes = next_scopes;
        self.entries.push(Entry {
            digest: *blake3::hash(bytes).as_bytes(),
            byte_len,
            scopes,
            part,
        });
        Ok(())
    }

    /// The persisted form: dictionary, then each segment's digest, length, blank
    /// scope count and sealed part, closed by a BLAKE3 checksum of everything before
    /// it. Byte-deterministic.
    ///
    /// # Errors
    /// [`SegmentSetError::Codec`] when the dictionary cannot be addressed.
    pub fn encode(&self) -> Result<Vec<u8>, SegmentSetError> {
        let mut out = Vec::new();
        out.extend_from_slice(MAGIC);
        out.push(VERSION);
        self.dictionary.encode(&mut out)?;
        varint(&mut out, self.entries.len() as u64);
        for entry in &self.entries {
            out.extend_from_slice(&entry.digest);
            varint(&mut out, entry.byte_len);
            varint(&mut out, entry.scopes);
            entry.part.encode(&mut out);
        }
        let checksum = blake3::hash(&out);
        out.extend_from_slice(checksum.as_bytes());
        Ok(out)
    }

    /// Read an index written by [`Self::encode`]. No segment is consulted.
    ///
    /// # Errors
    /// [`SegmentSetError::Format`] for a foreign, unsupported or damaged index and
    /// [`SegmentSetError::Codec`] for inconsistent content.
    pub fn decode(bytes: &[u8]) -> Result<Self, SegmentSetError> {
        let body_len = bytes
            .len()
            .checked_sub(TRAILER)
            .ok_or(SegmentSetError::Format("truncated before its checksum"))?;
        let (body, checksum) = bytes.split_at(body_len);
        if blake3::hash(body).as_bytes().as_slice() != checksum {
            return Err(SegmentSetError::Format("checksum does not match"));
        }
        let rest = body
            .strip_prefix(MAGIC.as_slice())
            .ok_or(SegmentSetError::Format("not a segment set index"))?;
        let (&version, rest) = rest
            .split_first()
            .ok_or(SegmentSetError::Format("truncated before its version"))?;
        if version != VERSION {
            return Err(SegmentSetError::Format("unsupported version"));
        }
        let (dictionary, used) = GlobalDictionary::decode(rest)?;
        let mut rest = &rest[used..];
        let count = read_varint(&mut rest)?;
        let dictionary_len = dictionary.len() as u64;
        let mut entries = Vec::new();
        let mut scopes = 0_u64;
        for _ in 0..count {
            let (digest, tail) = rest
                .split_first_chunk::<32>()
                .ok_or(PartsCodecError::Truncated)?;
            rest = tail;
            let byte_len = read_varint(&mut rest)?;
            let segment_scopes = read_varint(&mut rest)?;
            let (part, used) = PagePart::decode(rest, dictionary_len)?;
            rest = &rest[used..];
            scopes = scopes
                .checked_add(segment_scopes)
                .ok_or(SegmentSetError::Capacity)?;
            entries
                .try_reserve(1)
                .map_err(|_| SegmentSetError::Capacity)?;
            entries.push(Entry {
                digest: *digest,
                byte_len,
                scopes: segment_scopes,
                part,
            });
        }
        if !rest.is_empty() {
            return Err(SegmentSetError::Format("trailing bytes"));
        }
        Ok(Self {
            dictionary,
            entries,
            scopes,
        })
    }

    /// Install the index over `source` without reading any segment.
    ///
    /// `capacity` bounds each later segment decode. The returned dataset is read
    /// through [`PagedDataset::query_view`].
    ///
    /// # Errors
    /// [`SegmentSetError::Seal`] when the parts and the provider disagree, which
    /// the index built here never does.
    pub fn open(
        self,
        source: Arc<dyn SegmentSource>,
        capacity: ReadCapacity,
    ) -> Result<PagedDataset, SegmentSetError> {
        let mut hasher = blake3::Hasher::new();
        hasher.update(IDENTITY.as_bytes());
        hasher.update(&(self.entries.len() as u64).to_le_bytes());
        let mut segments = Vec::with_capacity(self.entries.len());
        let mut parts = Vec::with_capacity(self.entries.len());
        let mut scope_base = 0_u64;
        for entry in self.entries {
            hasher.update(&entry.digest);
            hasher.update(&entry.byte_len.to_le_bytes());
            segments.push(Segment {
                digest: entry.digest,
                byte_len: entry.byte_len,
                scope_base,
            });
            scope_base += entry.scopes;
            parts.push(entry.part);
        }
        let mut word = [0_u8; 8];
        word.copy_from_slice(&hasher.finalize().as_bytes()[..8]);
        let generation = PageGeneration(u64::from_le_bytes(word));
        let provider = Arc::new(SegmentProvider {
            source,
            capacity,
            segments: segments.into_boxed_slice(),
            generation,
        });
        Ok(PagedDataset::from_parts(
            self.dictionary,
            provider,
            generation,
            parts,
        )?)
    }
}

fn varint(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

fn read_varint(bytes: &mut &[u8]) -> Result<u64, PartsCodecError> {
    let mut value = 0_u64;
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = bytes.split_first().ok_or(PartsCodecError::Truncated)?;
        *bytes = rest;
        let bits = u64::from(byte & 0x7f);
        if shift == 63 && bits > 1 {
            return Err(PartsCodecError::Malformed("varint exceeds 64 bits"));
        }
        value |= bits << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
    }
    Err(PartsCodecError::Malformed("varint exceeds 64 bits"))
}

#[derive(Debug, Clone, Copy)]
struct Segment {
    digest: [u8; 32],
    byte_len: u64,
    scope_base: u64,
}

/// The page provider of one opened set.
struct SegmentProvider {
    source: Arc<dyn SegmentSource>,
    capacity: ReadCapacity,
    segments: Box<[Segment]>,
    generation: PageGeneration,
}

impl PageProvider for SegmentProvider {
    fn page_count(&self) -> u64 {
        self.segments.len() as u64
    }

    fn generation(&self) -> PageGeneration {
        self.generation
    }

    fn materialize(&self, page: PageId) -> Result<PageMaterialization, PageFault> {
        let segment = usize::try_from(page.0)
            .ok()
            .and_then(|index| self.segments.get(index))
            .ok_or_else(|| PageFault::provider(page, "page is not a segment of the set"))?;
        let bytes = self
            .source
            .segment(page.0)
            .map_err(|cause| PageFault::provider(page, cause.to_string()))?;
        if bytes.len() as u64 != segment.byte_len
            || blake3::hash(&bytes).as_bytes() != &segment.digest
        {
            return Err(PageFault::invalid_data(
                page,
                "segment bytes differ from the bytes the index was built over",
            ));
        }
        let (dataset, _) = read_scoped_rdf_dataset(
            &bytes,
            self.capacity,
            &SignatureInputs::default(),
            segment.scope_base,
        )
        .map_err(|cause| PageFault::invalid_data(page, cause.to_string()))?;
        Ok(PageMaterialization::new(
            dataset,
            self.generation,
            segment.byte_len,
        ))
    }
}
