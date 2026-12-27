// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! A set of GTS v2 segment files queried as one lazily materialized dataset. The
//! contract is on [`SegmentSetIndex`], the public entry point.

use core::fmt;
use std::borrow::Cow;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::sync::{Arc, Mutex, OnceLock};

use purrdf_core::bytes::put_u64_le;
use purrdf_core::{
    GlobalDictionary, PageFault, PageGeneration, PageId, PageMaterialization, PagePart,
    PageProvider, PagedDataset, PagedFreezeError, PagedQueryLimits, PagedQueryView,
    PartsCodecError,
};
use purrdf_gts::v2::{ReadCapacity, SignatureInputs};
use purrdf_hash::Domain;
use purrdf_hash::blake3;
use purrdf_hash::hex::Digest32;
use purrdf_lex::allocation::StorageError;

use super::generation_two::{GtsV2DatasetError, read_scoped_rdf_dataset};

const MAGIC: &[u8; 8] = b"PRDFSSET";
const VERSION: u8 = 2;
const IDENTITY: Domain = Domain::new(b"purrdf-rdf/gts-segment-set/v1");
const TRAILER: usize = 32;
const CHUNK_HEADER: usize = 8 + TRAILER;
const ENTRY_HEADER: usize = 32 + 8 + 8 + CHUNK_HEADER;
const PREFIX_LEN: usize = 8 + 1 + 8;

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
    /// Memory for the index metadata could not be allocated.
    Storage(StorageError),
    /// The index reader failed to read or seek.
    IndexIo(std::io::Error),
    /// Another operation panicked while holding the index reader.
    IndexReaderPoisoned,
}

impl fmt::Display for SegmentSetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(cause) => write!(f, "segment is not readable generation 2 RDF: {cause}"),
            Self::Seal(cause) => write!(f, "segment metadata cannot be sealed: {cause}"),
            Self::Codec(cause) => cause.fmt(f),
            Self::Format(reason) => write!(f, "segment set index refused: {reason}"),
            Self::Capacity => f.write_str("segment set exceeds its counters"),
            Self::Storage(cause) => write!(f, "segment index storage refused: {cause}"),
            Self::IndexIo(cause) => write!(f, "segment index cannot be read: {cause}"),
            Self::IndexReaderPoisoned => f.write_str("segment index reader is poisoned"),
        }
    }
}

impl std::error::Error for SegmentSetError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Read(cause) => Some(&**cause),
            Self::Seal(cause) => Some(cause),
            Self::Codec(cause) => Some(cause),
            Self::Storage(cause) => Some(cause),
            Self::IndexIo(cause) => Some(cause),
            Self::Format(_) | Self::Capacity | Self::IndexReaderPoisoned => None,
        }
    }
}

impl thin_rust_error::StructuredError for SegmentSetError {
    thin_rust_error::error_visit! {
        Read(cause) => "gts-segment-set-read" { "cause" => Cause(&**cause) },
        Seal(cause) => "gts-segment-set-seal" { "cause" => Cause(cause) },
        Codec(cause) => "gts-segment-set-codec" { "cause" => Cause(cause) },
        Format(reason) => "gts-segment-set-format" { "reason" => Text(reason) },
        Capacity => "gts-segment-set-capacity" {},
        Storage(cause) => "gts-segment-set-storage" { "cause" => Cause(cause) },
        IndexIo(cause) => "gts-segment-set-index-io" { "cause" => Cause(cause) },
        IndexReaderPoisoned => "gts-segment-set-index-reader-poisoned" {},
    }
}

impl From<GtsV2DatasetError> for SegmentSetError {
    fn from(cause: GtsV2DatasetError) -> Self {
        Self::Read(Box::new(cause))
    }
}

thin_rust_error::variant_from!(SegmentSetError {
    Seal(PagedFreezeError),
    Codec(PartsCodecError),
    Storage(StorageError),
    IndexIo(std::io::Error),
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
/// the segments. [`open_persisted`](Self::open_persisted) reopens the saved set
/// without reading segment bodies or decoding dictionary and page metadata.
///
/// # Contract
///
/// - The segments are quad-disjoint: no quad, reifier binding or annotation
///   occurs in two segments. The set skips the overlap ledger a general seal
///   keeps, so an overlap is not detected and is answered once per segment
///   holding it. A time partition alone does not establish disjointness.
/// - Blank nodes belong to their file. Two segments never share a blank node,
///   even when their wire labels are equal.
/// - Each segment is read as an unauthenticated generation 2 file, as
///   [`read_gts_dataset`](super::read_gts_dataset) reads one, and must be
///   complete. A segment is bound to the index by its length and BLAKE3 digest,
///   so a changed segment is refused when it is fetched.
/// - Opening a persisted set reads a fixed-size directory entry per segment.
///   First query preparation verifies and decodes the metadata without reading
///   a segment. A segment is fetched only after the query admits it.
/// - Evaluation goes through [`PagedDataset::query_view`] and an evaluator's
///   fallible view entry point; a segment that cannot be produced is a typed
///   failure of the operation, never an absent fact.
#[derive(Debug, Clone)]
pub struct SegmentSetIndex {
    dictionary: GlobalDictionary,
    entries: Vec<Entry>,
    scopes: u64,
}

purrdf_hash::default_from_new!(SegmentSetIndex);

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
    /// Refuses a segment that is not complete generation 2 RDF within
    /// `capacity`, a metadata seal failure, or exhausted counters or storage.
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
        self.entries
            .try_reserve(1)
            .map_err(|_| StorageError::AllocationFailed)?;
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

    /// The byte-deterministic persisted form: a checksummed directory followed by
    /// separately checksummed dictionary and sealed page parts.
    ///
    /// # Errors
    /// Returns a size, storage or codec refusal.
    pub fn encode(&self) -> Result<Vec<u8>, SegmentSetError> {
        let mut directory = Vec::new();
        resize_bytes(
            &mut directory,
            directory_len(self.entries.len())?
                .checked_add(PREFIX_LEN + TRAILER)
                .ok_or(SegmentSetError::Capacity)?,
        )?;
        let payload_start = directory.len();
        let checksum_start = payload_start - TRAILER;
        directory[..MAGIC.len()].copy_from_slice(MAGIC);
        directory[MAGIC.len()] = VERSION;
        put_u64_le(&mut directory, MAGIC.len() + 1, self.entries.len() as u64)
            .ok_or(SegmentSetError::Capacity)?;
        self.dictionary.encode(&mut directory)?;
        write_chunk_header(&mut directory, PREFIX_LEN, payload_start)?;
        for (index, entry) in self.entries.iter().enumerate() {
            let start = PREFIX_LEN + CHUNK_HEADER + index * ENTRY_HEADER;
            let header = &mut directory[start..start + ENTRY_HEADER];
            header[..32].copy_from_slice(&entry.digest);
            put_u64_le(header, 32, entry.byte_len).ok_or(SegmentSetError::Capacity)?;
            put_u64_le(header, 40, entry.scopes).ok_or(SegmentSetError::Capacity)?;
            let offset = directory.len();
            entry.part.encode(&mut directory)?;
            write_chunk_header(&mut directory, start + ENTRY_HEADER - CHUNK_HEADER, offset)?;
        }
        let checksum = blake3::hash(&directory[..checksum_start]);
        directory[checksum_start..payload_start].copy_from_slice(checksum.as_bytes());
        Ok(directory)
    }

    /// Read an index written by [`Self::encode`]. No segment is consulted.
    ///
    /// # Errors
    /// Returns an index read failure, including premature end of input, or a
    /// format, codec or storage refusal.
    pub fn decode(bytes: &[u8]) -> Result<Self, SegmentSetError> {
        let mut reader = Cursor::new(bytes);
        let directory = read_directory(&mut reader)?;
        Self::decode_index(&directory, &mut reader)
    }

    /// Open a persisted set by reading and checking only its directory.
    ///
    /// The reader must expose the entire index as one stable byte sequence,
    /// beginning at offset zero. The directory is checked for accidental damage,
    /// not authenticated. Before querying a foreign seal, check its segment
    /// inventory independently and verify its indexed parts with
    /// [`PersistedSegmentSet::verify_parts`].
    ///
    /// # Errors
    /// Returns an index I/O failure or a refusal for an invalid directory, extent
    /// or capacity. Payload failures are reported by [`PersistedSegmentSet::query_view`].
    pub fn open_persisted<R: Read + Seek + Send>(
        mut reader: R,
        source: Arc<dyn SegmentSource>,
        capacity: ReadCapacity,
    ) -> Result<PersistedSegmentSet<R>, SegmentSetError> {
        let directory = read_directory(&mut reader)?;
        Ok(PersistedSegmentSet {
            pending: Mutex::new(Some((directory, reader))),
            source,
            capacity,
            dataset: OnceLock::new(),
        })
    }

    fn decode_index(
        directory: &IndexDirectory,
        reader: &mut impl Read,
    ) -> Result<Self, SegmentSetError> {
        let mut count_entries = directory.entries.as_slice();
        let mut scratch = Vec::new();
        let dictionary_bytes = read_chunk(&mut count_entries, reader, &mut scratch)?;
        let (dictionary, used) = GlobalDictionary::decode(dictionary_bytes)?;
        if used != dictionary_bytes.len() {
            return Err(SegmentSetError::Format("trailing bytes in dictionary"));
        }
        let dictionary_len = dictionary.len() as u64;
        let mut entries = Vec::new();
        entries
            .try_reserve_exact(directory.count)
            .map_err(|_| StorageError::AllocationFailed)?;
        let mut scopes = 0_u64;
        for _ in 0..directory.count {
            let digest = *take_array(&mut count_entries)?;
            let byte_len = u64::from_le_bytes(*take_array(&mut count_entries)?);
            let segment_scopes = u64::from_le_bytes(*take_array(&mut count_entries)?);
            let part_bytes = read_chunk(&mut count_entries, reader, &mut scratch)?;
            let (part, used) = PagePart::decode(part_bytes, dictionary_len)?;
            if used != part_bytes.len() {
                return Err(SegmentSetError::Format("trailing bytes in page part"));
            }
            if part.byte_charge() != byte_len {
                return Err(SegmentSetError::Format(
                    "segment length differs from the sealed page byte charge",
                ));
            }
            scopes = scopes
                .checked_add(segment_scopes)
                .ok_or(SegmentSetError::Capacity)?;
            entries.push(Entry {
                digest,
                byte_len,
                scopes: segment_scopes,
                part,
            });
        }
        Ok(Self {
            dictionary,
            entries,
            scopes,
        })
    }

    fn attach(
        self,
        source: Arc<dyn SegmentSource>,
        capacity: ReadCapacity,
    ) -> Result<PagedDataset, SegmentSetError> {
        let mut hasher = blake3::Hasher::new();
        hasher.update(IDENTITY.as_bytes());
        hasher.update(&(self.entries.len() as u64).to_le_bytes());
        let mut segments = Vec::new();
        let mut parts = Vec::new();
        segments
            .try_reserve_exact(self.entries.len())
            .map_err(|_| StorageError::AllocationFailed)?;
        parts
            .try_reserve_exact(self.entries.len())
            .map_err(|_| StorageError::AllocationFailed)?;
        let mut scope_base = 0_u64;
        for entry in self.entries {
            hasher.update(&entry.digest);
            hasher.update(&entry.byte_len.to_le_bytes());
            segments.push(Segment {
                digest: entry.digest,
                byte_len: entry.byte_len,
                scope_base,
                scopes: entry.scopes,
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

/// A persisted directory opened over seekable metadata and independently supplied
/// segment bodies. First query preparation reads the sealed metadata once and
/// shares the result or failure with concurrent and subsequent operations.
pub struct PersistedSegmentSet<R> {
    pending: Mutex<Option<(IndexDirectory, R)>>,
    source: Arc<dyn SegmentSource>,
    capacity: ReadCapacity,
    dataset: OnceLock<Result<PagedDataset, Arc<SegmentSetError>>>,
}

impl<R> fmt::Debug for PersistedSegmentSet<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PersistedSegmentSet")
            .field("prepared", &self.dataset.get().map(Result::is_ok))
            .finish_non_exhaustive()
    }
}

impl<R: Read + Seek + Send> PersistedSegmentSet<R> {
    /// Prepare an operation-local view for a fallible evaluator.
    ///
    /// Preparation reads and verifies all index payloads before any summary may
    /// authorize a skip. It does not read or charge any segment body.
    ///
    /// # Errors
    /// Returns an index read, integrity, decoding, or dataset construction failure.
    pub fn query_view(
        &self,
        limits: PagedQueryLimits,
    ) -> Result<PagedQueryView<'_>, Arc<SegmentSetError>> {
        self.dataset().map(|dataset| dataset.query_view(limits))
    }

    /// Read every indexed segment and check its contents against the sealed metadata.
    ///
    /// This is a cold certification pass, not part of normal opening or querying.
    /// It does not establish that the index includes every intended segment.
    ///
    /// # Errors
    /// Returns an index preparation failure, segment read failure or seal mismatch.
    pub fn verify_parts(&self) -> Result<(), Arc<SegmentSetError>> {
        self.dataset()?
            .verify_parts()
            .map_err(|cause| Arc::new(cause.into()))
    }

    fn dataset(&self) -> Result<&PagedDataset, Arc<SegmentSetError>> {
        self.dataset
            .get_or_init(|| self.prepare().map_err(Arc::new))
            .as_ref()
            .map_err(Arc::clone)
    }

    fn prepare(&self) -> Result<PagedDataset, SegmentSetError> {
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| SegmentSetError::IndexReaderPoisoned)?;
        let (directory, reader) = pending
            .as_mut()
            .ok_or(SegmentSetError::IndexReaderPoisoned)?;
        let result = SegmentSetIndex::decode_index(directory, reader)
            .and_then(|index| index.attach(self.source.clone(), self.capacity));
        *pending = None;
        result
    }
}

struct IndexDirectory {
    count: usize,
    entries: Vec<u8>,
}

fn write_chunk_header(
    index: &mut [u8],
    header: usize,
    payload: usize,
) -> Result<(), SegmentSetError> {
    let (prefix, bytes) = index.split_at_mut(payload);
    put_u64_le(prefix, header, bytes.len() as u64).ok_or(SegmentSetError::Capacity)?;
    prefix[header + 8..header + CHUNK_HEADER].copy_from_slice(blake3::hash(bytes).as_bytes());
    Ok(())
}

fn directory_len(count: usize) -> Result<usize, SegmentSetError> {
    count
        .checked_mul(ENTRY_HEADER)
        .and_then(|size| size.checked_add(CHUNK_HEADER))
        .ok_or(SegmentSetError::Capacity)
}

fn read_directory(reader: &mut (impl Read + Seek)) -> Result<IndexDirectory, SegmentSetError> {
    let end = reader.seek(SeekFrom::End(0))?;
    reader.seek(SeekFrom::Start(0))?;
    let mut prefix = [0; PREFIX_LEN];
    reader.read_exact(&mut prefix)?;
    let mut entries = prefix
        .strip_prefix(MAGIC.as_slice())
        .ok_or(SegmentSetError::Format("not a segment set index"))?;
    if *take_array::<1>(&mut entries)? != [VERSION] {
        return Err(SegmentSetError::Format("unsupported version"));
    }
    let count = usize::try_from(u64::from_le_bytes(*take_array(&mut entries)?))
        .map_err(|_| SegmentSetError::Capacity)?;
    let size = directory_len(count)?;
    let metadata_offset = (size as u64)
        .checked_add((PREFIX_LEN + TRAILER) as u64)
        .filter(|offset| *offset <= end)
        .ok_or(PartsCodecError::Truncated)?;
    let mut entries = Vec::new();
    reader.read_exact(resize_bytes(&mut entries, size)?)?;
    let mut checksum = [0; TRAILER];
    reader.read_exact(&mut checksum)?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(&prefix);
    hasher.update(&entries);
    if hasher.finalize().as_bytes() != &checksum {
        return Err(SegmentSetError::Format("directory checksum does not match"));
    }
    let mut expected = metadata_offset;
    for chunk in std::iter::once(&entries[..CHUNK_HEADER]).chain(
        entries[CHUNK_HEADER..]
            .as_chunks::<ENTRY_HEADER>()
            .0
            .iter()
            .map(|record| &record[ENTRY_HEADER - CHUNK_HEADER..]),
    ) {
        let mut chunk = chunk;
        let length = u64::from_le_bytes(*take_array(&mut chunk)?);
        expected = expected
            .checked_add(length)
            .ok_or(SegmentSetError::Capacity)?;
    }
    if expected != end {
        return Err(SegmentSetError::Format(
            "index extent disagrees with directory",
        ));
    }
    Ok(IndexDirectory { count, entries })
}

fn take_array<'a, const N: usize>(bytes: &mut &'a [u8]) -> Result<&'a [u8; N], PartsCodecError> {
    let (array, rest) = bytes
        .split_first_chunk()
        .ok_or(PartsCodecError::Truncated)?;
    *bytes = rest;
    Ok(array)
}

fn read_chunk<'a>(
    directory: &mut &[u8],
    reader: &mut impl Read,
    scratch: &'a mut Vec<u8>,
) -> Result<&'a [u8], SegmentSetError> {
    let length = usize::try_from(u64::from_le_bytes(*take_array(directory)?))
        .map_err(|_| SegmentSetError::Capacity)?;
    let checksum = take_array::<TRAILER>(directory)?;
    reader.read_exact(resize_bytes(scratch, length)?)?;
    if blake3::hash(scratch).as_bytes() != checksum {
        return Err(SegmentSetError::Format(
            "metadata chunk checksum does not match",
        ));
    }
    Ok(scratch)
}

fn resize_bytes(bytes: &mut Vec<u8>, len: usize) -> Result<&mut [u8], SegmentSetError> {
    bytes
        .try_reserve_exact(len.saturating_sub(bytes.len()))
        .map_err(|_| StorageError::AllocationFailed)?;
    bytes.resize(len, 0);
    Ok(bytes)
}

#[derive(Debug, Clone, Copy)]
struct Segment {
    digest: [u8; 32],
    byte_len: u64,
    scope_base: u64,
    scopes: u64,
}

/// Evidence that a segment differs from the index used to open its set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentMismatch {
    /// The segment size changed.
    Length {
        /// Indexed byte count.
        expected: u64,
        /// Observed byte count.
        actual: u64,
    },
    /// A segment with the indexed length has different content.
    Digest {
        /// Indexed content digest.
        expected: Digest32,
        /// Observed content digest.
        actual: Digest32,
    },
    /// The decoded blank node scopes differ from the index.
    BlankScopes {
        /// Indexed number of scopes.
        expected: u64,
        /// Decoded number of scopes.
        actual: u64,
    },
}

impl fmt::Display for SegmentMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Length { expected, actual } => write!(
                f,
                "segment length differs from the index: expected {expected} bytes, got {actual}"
            ),
            Self::Digest { expected, actual } => write!(
                f,
                "segment bytes differ from the bytes the index was built over: expected {expected}, got {actual}"
            ),
            Self::BlankScopes { expected, actual } => write!(
                f,
                "segment blank scope count differs from the index: expected {expected}, got {actual}"
            ),
        }
    }
}

impl std::error::Error for SegmentMismatch {}
impl thin_rust_error::StructuredError for SegmentMismatch {
    thin_rust_error::error_visit! {
        Length { expected, actual } => "gts-segment-length" {
            "expected" => ByteCount(u128::from(*expected)), "actual" => ByteCount(u128::from(*actual)),
        },
        Digest { expected, actual } => "gts-segment-digest" {
            "expected" => Record(expected), "actual" => Record(actual),
        },
        BlankScopes { expected, actual } => "gts-segment-blank-scopes" {
            "expected" => Unsigned(u128::from(*expected)), "actual" => Unsigned(u128::from(*actual)),
        },
    }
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
            .map_err(|cause| PageFault::provider_read(page, cause))?;
        let actual = bytes.len() as u64;
        if actual != segment.byte_len {
            return Err(PageFault::invalid_native(
                page,
                SegmentMismatch::Length {
                    expected: segment.byte_len,
                    actual,
                },
            ));
        }
        let actual = *blake3::hash(&bytes).as_bytes();
        if actual != segment.digest {
            return Err(PageFault::invalid_native(
                page,
                SegmentMismatch::Digest {
                    expected: segment.digest.into(),
                    actual: actual.into(),
                },
            ));
        }
        let (dataset, scopes) = read_scoped_rdf_dataset(
            &bytes,
            self.capacity,
            &SignatureInputs::default(),
            segment.scope_base,
        )
        .map_err(|cause| PageFault::provider_native(page, cause))?;
        if scopes != segment.scopes {
            return Err(PageFault::invalid_native(
                page,
                SegmentMismatch::BlankScopes {
                    expected: segment.scopes,
                    actual: scopes,
                },
            ));
        }
        Ok(PageMaterialization::new(
            dataset,
            self.generation,
            segment.byte_len,
        ))
    }
}
