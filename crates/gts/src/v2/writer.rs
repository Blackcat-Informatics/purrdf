// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::fmt;
use core::num::NonZeroU64;
use std::collections::TryReserveError;
use std::io::{self, Write};

use purrdf_core::canonical_labelling::{LabellingCapacity, Limit, ViewError};
use purrdf_hash::blake3::Hasher;
use purrdf_lex::allocation::try_boxed;
use purrdf_lex::cbor::head;

use super::fields::write_option;
use super::header::HEADER_CONTEXT;
use super::link::frame_hasher;
use super::parity::{EncodedParity, GEOMETRY_ONE, Recorder, RecordingWriter};
use super::payload::{
    ZSTD, matches_zstd_header, payload_digest, payload_digest_parts, stored_digest,
};
use super::profile::DIST_SIZE_CEILING;
use super::rdf::{unit_digest, unit_digest_parts};
use super::{
    BLAKE3_256, CanonicalForm, DIGEST_LENGTH, FRAME_FIELDS, FRAME_KIND, FoldError, FrameField,
    FrameType, Lineage, Profile, Range, RangeFull, ReadLabellingError, ValueName,
};

mod append;
mod blob;
#[cfg(test)]
pub(super) use blob::{cut, gear_table, paired_cut};
mod compact;
mod compression;
mod container;
#[cfg(test)]
mod continuation;
#[cfg(test)]
pub(super) use continuation::continued;
mod cosign;
mod dictionary;
mod files;
mod index;
#[cfg(test)]
pub(super) use index::tests::index_admission;
mod index_frames;
mod indexed_blob;
mod live_terms;
mod orphan;
mod packs;
mod positions;
mod rdf;
#[cfg(test)]
pub(super) use rdf::iri_payload;
pub(super) use rdf::write_value;
mod references;
mod resync;
mod retained;
mod reuse;
mod sealing;
mod signature;
pub(super) mod state;
pub(super) mod storage;
mod summary;

pub use append::{
    AppendOutcome, CheckedAppend, CheckedAppendError, DedicatedAppend, append_checked,
    append_checked_with, append_dedicated_checked,
};
pub(crate) use compact::ConstructedCanonical;
pub(super) use compact::write_structure;
pub use compact::{
    CanonicalBlob, Compaction, CompactionOutcome, CompactionStop, compact, compact_segment,
    compact_with, write_canonical_segment,
};
use compression::FrameEncoder;
pub use compression::{CompressionLevelError, FrameCompression};
pub use container::{
    ContainerBlob, ContainerExportCommits, ContainerWriteError, append_container_export,
};
pub use cosign::{
    CoSignError, append_cosigned_commit, append_cosigned_commit_with_inputs,
    append_cosigned_commit_with_mode,
};
pub(super) use dictionary::Dictionary;
pub use files::{FilesAppendError, FilesBlob, FilesWriteProblem, append_files_segment};
pub use index::{write_indexed_rdf_segment, write_live_indexed_rdf_segment};
pub use index_frames::{PostingGroup, SourceIndex, SourceIndexFamily, StringIndex};
pub use indexed_blob::{BlobIndex, BlobIndexes, BlobSegmentOptions, write_indexed_blob_segment};
pub use live_terms::{LiveLine, LiveTerm, TermHandle, TermTableBound};
pub use orphan::{OrphanClose, OrphanCloseError, close_orphan};
pub use packs::{PackMember, PackWritten};
pub use positions::FramePosition;
pub use rdf::{rdf_segment_bytes, write_rdf_segment};
pub(super) use references::ReferenceRecords;
pub use resync::DisplacedAppend;
pub use reuse::{FilterLayout, PayloadReuse, ReuseCounters, ReuseRetained};
pub use sealing::{Audience, PrivatePack, RecipientWriter, SealedWriteError, WrapRecipient};
#[cfg(test)]
pub(super) use signature::order_composite;
pub(super) use signature::prepare_snapshot_authority;
pub use signature::{CompositeSigning, SignatureWriteError};
pub use summary::{Membership, SegmentSummary, SummaryBound, SummaryLaw, ValueRange};

type Digest = [u8; DIGEST_LENGTH];

/// A failure while appending a generation 2 frame to a segment.
#[derive(Debug)]
#[non_exhaustive]
pub enum SegmentWriteError {
    /// The sink reported an error. The stream may end inside a frame.
    Io(io::Error),
    /// The source failed or its length differed from the declaration.
    BlobSource(io::Error),
    /// The number of chunks exceeds the caller's recipe capacity.
    BlobChunkLimit(usize),
    /// An earlier frame write failed and the sink may contain a partial item.
    IncompleteFrame,
    /// The segment has reached the maximum range leaf count.
    RangeFull(RangeFull),
    /// The dictionary would exceed the term ID range.
    DictionaryFull,
    /// The supplied fold contains held rows or an overflowing multiplicity.
    IncompleteFold,
    /// A Files archive violates a profile or authoring requirement.
    Files(FilesWriteProblem),
    /// A Bundle archive violates a profile or authoring requirement.
    Bundle(super::BundleWriteProblem),
    /// A reference record uses a term absent from the supplied fold.
    ReferenceTerm(FoldError),
    /// A value declaration needs at least one nonempty unit.
    EmptyValue,
    /// A pack needs at least one member.
    EmptyPack,
    /// A packed chunk has no bytes.
    EmptyPackChunk {
        /// Zero-based position of the empty chunk in the pack.
        member: usize,
    },
    /// The members' bytes exceed the pack's target size.
    PackTooLarge {
        /// Total member bytes the call supplied, saturated on overflow.
        required: u64,
        /// The target size the caller stated.
        target: u64,
    },
    /// The signature list could not be prepared.
    Signature(SignatureWriteError),
    /// The segment's fold could not be labelled for its closing index.
    Labelling(ViewError<io::Error>),
    /// The source read could not complete the labelling procedure.
    SourceLabelling(Box<ReadLabellingError>),
    /// The source registry check or a nested file read failed.
    SourceRead(Box<super::ReadError>),
    /// Storage for the segment or its source diagnostics could not be reserved.
    Allocation(TryReserveError),
    /// A canonical frame exceeds the fixed distribution profile ceiling.
    DistributionSize {
        /// Frame whose size prevents distribution.
        frame_type: FrameType,
        /// Field whose byte length exceeded the ceiling.
        field: FrameField,
        /// Observed byte length.
        length: u64,
    },
    /// A term operation needs a term table and the writer holds none.
    TermTableAbsent,
    /// A term handle names an id this writer's table has not reserved.
    TermHandle {
        /// The identifier the handle names.
        id: u64,
    },
    /// A term handle names a term the position does not admit.
    TermPosition {
        /// The identifier the handle names.
        id: u64,
    },
    /// A typed time value cannot be written as a timestamp.
    TermTime(purrdf_xsd::rfc3339::FormatError),
    /// A typed time value precedes year 0001.
    TermTimeRange {
        /// Seconds since the Unix epoch.
        seconds: i64,
    },
    /// The segment was closed with its index; nothing more can be appended.
    Closed,
    /// Two blob declarations share a digest.
    DuplicateBlob(ValueName),
    /// The writer was not opened to track a closing index.
    ClosingIndexAbsent,
    /// The closing index of a closable writer cannot cover this frame type.
    UncoveredContent {
        /// The frame type the writer refused.
        frame_type: FrameType,
    },
    /// Payload reuse must be elected before the first frame.
    ReuseElection,
    /// The summary, string index or source index violates a rule that a
    /// reader judges at admission: an interval, a bound, an order or a field.
    Summary(super::WireError),
    /// The same kind of index was requested more than once for a single blob.
    DuplicateBlobIndex(BlobIndex),
    /// The requested substring filter could not be constructed.
    UnitFilter(super::UnitFilterError),
}

impl fmt::Display for SegmentWriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "could not write the GTS v2 frame ({error})"),
            Self::BlobSource(error) => write!(f, "could not read the GTS v2 blob source ({error})"),
            Self::BlobChunkLimit(limit) => write!(f, "GTS v2 blob exceeds {limit} chunks"),
            Self::IncompleteFrame => f.write_str("an earlier GTS v2 frame write did not complete"),
            Self::RangeFull(error) => error.fmt(f),
            Self::DictionaryFull => f.write_str("GTS v2 term IDs exceed the wire range"),
            Self::IncompleteFold => {
                f.write_str("GTS v2 RDF fold contains held rows or an overflowing multiplicity")
            }
            Self::Files(error) => error.fmt(f),
            Self::Bundle(error) => error.fmt(f),
            Self::ReferenceTerm(error) => error.fmt(f),
            Self::EmptyValue => f.write_str("GTS v2 value declarations require a nonempty value"),
            Self::EmptyPack => f.write_str("GTS v2 packs require at least one member"),
            Self::EmptyPackChunk { member } => {
                write!(f, "GTS v2 pack member {member} is an empty chunk")
            }
            Self::PackTooLarge { required, target } => write!(
                f,
                "GTS v2 pack members total {required} bytes, above the {target}-byte target"
            ),
            Self::Signature(error) => error.fmt(f),
            Self::Labelling(error) => error.fmt(f),
            Self::SourceLabelling(error) => error.fmt(f),
            Self::SourceRead(error) => error.fmt(f),
            Self::Allocation(error) => error.fmt(f),
            Self::TermTableAbsent => f.write_str("the GTS v2 segment writer holds no term table"),
            Self::TermHandle { id } => {
                write!(
                    f,
                    "GTS v2 term id {id} is not reserved by this writer's table"
                )
            }
            Self::TermPosition { id } => {
                write!(f, "GTS v2 term {id} is not admitted in this position")
            }
            Self::TermTime(error) => write!(f, "could not format GTS v2 typed timestamp ({error})"),
            Self::TermTimeRange { seconds } => {
                write!(f, "GTS v2 typed timestamp {seconds} precedes year 0001")
            }
            Self::Closed => f.write_str("the GTS v2 segment is closed and takes no more frames"),
            Self::DuplicateBlob(name) => write!(
                f,
                "GTS v2 blob digest of a {}-byte value is declared more than once",
                name.length
            ),
            Self::ClosingIndexAbsent => {
                f.write_str("the GTS v2 segment writer does not track a closing index")
            }
            Self::UncoveredContent { frame_type } => write!(
                f,
                "a GTS v2 closable segment cannot cover a {frame_type:?} frame in its closing index"
            ),
            Self::ReuseElection => f.write_str("elect GTS v2 payload reuse before the first frame"),
            Self::Summary(error) => {
                write!(f, "the GTS v2 summary or index frame is refused ({error})")
            }
            Self::DuplicateBlobIndex(index) => write!(
                f,
                "the GTS v2 blob {} index was requested more than once",
                index.name()
            ),
            Self::UnitFilter(error) => error.fmt(f),
            Self::DistributionSize {
                frame_type,
                field,
                length,
            } => write!(
                f,
                "GTS v2 distribution {frame_type:?} frame {field:?} is {length} bytes, over the {DIST_SIZE_CEILING}-byte ceiling"
            ),
        }
    }
}

impl std::error::Error for SegmentWriteError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) | Self::BlobSource(error) => Some(error),
            Self::RangeFull(error) => Some(error),
            Self::Signature(error) => Some(error),
            Self::TermTime(error) => Some(error),
            Self::Summary(error) => Some(error),
            Self::UnitFilter(error) => Some(error),
            Self::Files(error) => Some(error),
            Self::Bundle(error) => Some(error),
            Self::ReferenceTerm(error) => Some(error),
            Self::Labelling(error) => Some(error),
            Self::SourceLabelling(error) => Some(error.as_ref()),
            Self::SourceRead(error) => Some(error.as_ref()),
            Self::Allocation(error) => Some(error),
            Self::IncompleteFrame
            | Self::BlobChunkLimit(_)
            | Self::DictionaryFull
            | Self::TermTableAbsent
            | Self::TermHandle { .. }
            | Self::TermPosition { .. }
            | Self::TermTimeRange { .. }
            | Self::Closed
            | Self::DuplicateBlob(_)
            | Self::DuplicateBlobIndex(_)
            | Self::ClosingIndexAbsent
            | Self::UncoveredContent { .. }
            | Self::ReuseElection
            | Self::IncompleteFold
            | Self::EmptyValue
            | Self::EmptyPack
            | Self::EmptyPackChunk { .. }
            | Self::PackTooLarge { .. }
            | Self::DistributionSize { .. } => None,
        }
    }
}

impl thin_rust_error::StructuredError for SegmentWriteError {
    thin_rust_error::error_visit! {
        Io(cause) => "gts-v2-segment-write" { "cause" => Cause(cause) },
        BlobSource(cause) => "gts-v2-blob-source" { "cause" => Cause(cause) },
        BlobChunkLimit(limit) => "gts-v2-blob-chunks" { "limit" => Unsigned(*limit as u128) },
        IncompleteFrame => "gts-v2-incomplete-write" {},
        RangeFull(cause) => "gts-v2-segment-range-full" { "cause" => Cause(cause) },
        DictionaryFull => "gts-v2-dictionary-full" {},
        IncompleteFold => "gts-v2-incomplete-fold" {},
        Files(cause) => "gts-v2-files-write" { "cause" => Cause(cause) },
        Bundle(cause) => "gts-v2-bundle-write" { "cause" => Cause(cause) },
        ReferenceTerm(cause) => "gts-v2-reference-write-term" { "cause" => Cause(cause) },
        EmptyValue => "gts-v2-empty-value-declaration" {},
        EmptyPack => "gts-v2-empty-pack" {},
        EmptyPackChunk { member } => "gts-v2-empty-pack-chunk" { "member" => Unsigned(*member as u128) },
        PackTooLarge { required, target } => "gts-v2-pack-too-large" {
            "required" => ByteCount(u128::from(*required)),
            "target" => ByteCount(u128::from(*target))
        },
        Signature(cause) => "gts-v2-signature-write" { "cause" => Cause(cause) },
        Labelling(cause) => "gts-v2-index-labelling" { "cause" => Cause(cause) },
        SourceLabelling(cause) => "gts-v2-source-labelling" { "cause" => Cause(cause.as_ref()) },
        SourceRead(cause) => "gts-v2-source-read" { "cause" => Cause(cause.as_ref()) },
        Allocation(cause) => "gts-v2-segment-allocation" { "cause" => Cause(cause) },
        TermTableAbsent => "gts-v2-term-table-absent" {},
        TermHandle { id } => "gts-v2-term-handle" { "id" => Unsigned(u128::from(*id)) },
        TermPosition { id } => "gts-v2-term-position" { "id" => Unsigned(u128::from(*id)) },
        TermTime(cause) => "gts-v2-term-time" { "cause" => Cause(cause) },
        TermTimeRange { seconds } => "gts-v2-term-time-range" { "seconds" => Signed(i128::from(*seconds)) },
        Closed => "gts-v2-segment-closed" {},
        DuplicateBlob(name) => "gts-v2-duplicate-blob" {
            "digest" => Bytes(&name.digest),
            "length" => ByteCount(u128::from(name.length))
        },
        ClosingIndexAbsent => "gts-v2-closing-index-absent" {},
        UncoveredContent { frame_type } => "gts-v2-closing-index-uncovered" {
            "frame_type" => Unsigned(*frame_type as u128)
        },
        ReuseElection => "gts-v2-payload-reuse-election" {},
        Summary(cause) => "gts-v2-summary-refused" { "cause" => Cause(cause) },
        DuplicateBlobIndex(index) => "gts-v2-duplicate-blob-index" { "index" => Text(index.name()) },
        UnitFilter(cause) => "gts-v2-unit-filter" { "cause" => Cause(cause) },
        DistributionSize { frame_type, field, length } => "gts-v2-distribution-size" {
            "frame_type" => Unsigned(*frame_type as u128),
            "field" => Unsigned(*field as u128),
            "length" => ByteCount(u128::from(*length)),
            "ceiling" => ByteCount(u128::from(DIST_SIZE_CEILING))
        },
    }
}

thin_rust_error::variant_from!(SegmentWriteError { Io(io::Error), Allocation(TryReserveError) });

/// The zstd level of canonical segments written without an explicit choice.
pub(crate) const CANONICAL_LEVEL: i32 = 12;

#[derive(Clone, Copy)]
struct SegmentDeclaration<'a> {
    profile: Option<Profile>,
    canonical: Option<CanonicalForm>,
    lineage: Option<Lineage<&'a Digest>>,
}

/// Stream a registry 3 GTS v2 segment to a caller-owned sink.
#[derive(Debug)]
pub struct SegmentWriter<W> {
    sink: W,
    head: Option<Digest>,
    opener: Digest,
    range: Range,
    term_base: u128,
    live: Option<Box<live_terms::TermTable>>,
    parity: Option<Box<Recorder>>,
    index: Option<Box<index::IndexObservations>>,
    compression: Option<FrameEncoder>,
    distribution: bool,
    flush_frames: bool,
    live_interval: Option<u64>,
    positions: positions::Positions,
    reuse: Option<Box<reuse::ReuseIndex>>,
    /// The intervals the summaries written so far cover.
    summaries: super::summary::Intervals,
}

/// The decoded length below which a payload is stored plain and never
/// written as a reference: its direct form is no larger than either.
const COMPRESSION_THRESHOLD: usize = 64;

impl<W: Write> SegmentWriter<W> {
    /// Write the header of a new segment with no profile or canonical claim.
    ///
    /// # Errors
    /// Returns the sink error if the header cannot be written.
    pub fn new(sink: W) -> io::Result<Self> {
        Self::open(sink, None, None, None, None)
    }

    /// Write a header and emit parity for each completed four MiB span.
    ///
    /// A span's parity follows the ordinary frame that completed it. The
    /// writer leaves an unfinished span open when its sink is extracted.
    ///
    /// # Errors
    /// Returns an error if allocation or the header write fails.
    pub fn new_with_parity(sink: W) -> io::Result<Self> {
        let parity = try_boxed(Recorder::new()?).map_err(io::Error::other)?;
        Self::open(sink, Some(parity), None, None, None)
    }

    /// Start a live stream with the stream profile, commit cadence and parity.
    ///
    /// Full spans receive parity as they are reached. The caller can commit a
    /// short interval explicitly. Extracting the sink leaves a live prefix.
    ///
    /// # Errors
    /// Returns an error if allocation or the header write fails.
    pub fn new_live(sink: W) -> io::Result<Self> {
        let parity = try_boxed(Recorder::new()?).map_err(io::Error::other)?;
        Self::open_live(sink, parity, None)
    }

    /// Start a segment that [`Self::close_indexed`] can close with its index.
    ///
    /// The writer mirrors the terms, rows and blob declarations it writes, so
    /// that the closing index can state the statistics and content digest of
    /// the segment's fold. Resident memory grows for the writer's lifetime, not
    /// with a term table's bound:
    ///
    /// - one fold term per distinct term, one identifier-map entry per term
    ///   definition (a definition after a table reset adds an entry), each
    ///   `usize` wide, and one line per distinct row;
    /// - one entry per distinct blob with its media types, and no blob bytes;
    /// - one length per written frame, parity frames included;
    /// - one graph-directory range at each change of graph between rows of a
    ///   kind, one predicate count per distinct predicate identifier, and one
    ///   type run at each change of frame type.
    ///
    /// Only RDF frames, whole-blob frames, external blob declarations and
    /// commits can be appended. Any other frame type, including chunked blobs,
    /// values, bindings and suppressions, is refused with
    /// [`SegmentWriteError::UncoveredContent`] before anything is written.
    ///
    /// # Errors
    /// Returns an error if allocation or the header write fails.
    pub fn new_indexed(sink: W) -> io::Result<Self> {
        Self::open(sink, None, Some(Self::observations()?), None, None)
    }

    /// Start a closable segment that carries recovery parity.
    ///
    /// As [`Self::new_indexed`], with parity for each completed four MiB span.
    /// The writer holds the open span, up to four MiB, until close, which
    /// writes the parity frame of the final span.
    ///
    /// # Errors
    /// Returns an error if allocation or the header write fails.
    pub fn new_indexed_with_parity(sink: W) -> io::Result<Self> {
        let parity = try_boxed(Recorder::new_closing()?).map_err(io::Error::other)?;
        Self::open(sink, Some(parity), Some(Self::observations()?), None, None)
    }

    /// Start a closable live stream with the stream profile and parity.
    ///
    /// As [`Self::new_live`] and [`Self::new_indexed_with_parity`].
    ///
    /// # Errors
    /// Returns an error if allocation or the header write fails.
    pub fn new_indexed_live(sink: W) -> io::Result<Self> {
        let parity = try_boxed(Recorder::new_closing()?).map_err(io::Error::other)?;
        Self::open_live(sink, parity, Some(Self::observations()?))
    }

    /// Start a segment that [`Self::close_indexed`] closes with a structural
    /// index.
    ///
    /// The segment declares registry version three, the first that holds the
    /// structural index. The closing index states the type runs, graph
    /// directory, range root and pack members of the covered frames and no
    /// statistics or content digest, so closing labels nothing. The retained
    /// bounds are those of [`Self::new_indexed`], plus one digest, frame
    /// and member entry for every packed unit. Equal digests retain their
    /// separate entries. Closing allocates temporary storage for sorting them.
    ///
    /// # Errors
    /// Returns an error if allocation or the header write fails.
    pub fn new_structural_indexed(sink: W) -> io::Result<Self> {
        Self::open(
            sink,
            None,
            Some(Self::structural_observations()?),
            None,
            None,
        )
    }

    /// Start a structurally closable segment that carries recovery parity.
    ///
    /// As [`Self::new_structural_indexed`], with the parity of
    /// [`Self::new_indexed_with_parity`].
    ///
    /// # Errors
    /// Returns an error if allocation or the header write fails.
    pub fn new_structural_indexed_with_parity(sink: W) -> io::Result<Self> {
        let parity = try_boxed(Recorder::new_closing()?).map_err(io::Error::other)?;
        Self::open(
            sink,
            Some(parity),
            Some(Self::structural_observations()?),
            None,
            None,
        )
    }

    /// Start a structurally closable live stream with the stream profile and
    /// parity.
    ///
    /// As [`Self::new_structural_indexed_with_parity`] under the profile of
    /// [`Self::new_live`].
    ///
    /// # Errors
    /// Returns an error if allocation or the header write fails.
    pub fn new_structural_indexed_live(sink: W) -> io::Result<Self> {
        let parity = try_boxed(Recorder::new_closing()?).map_err(io::Error::other)?;
        Self::open_live(sink, parity, Some(Self::structural_observations()?))
    }

    fn observations() -> io::Result<Box<index::IndexObservations>> {
        try_boxed(index::IndexObservations::retaining()).map_err(io::Error::other)
    }

    fn structural_observations() -> io::Result<Box<index::IndexObservations>> {
        try_boxed(index::IndexObservations::retaining_structural()).map_err(io::Error::other)
    }

    /// Close the segment in place: write the closing index, the parity frame
    /// of the final span when the segment carries parity, the `offsets` item
    /// and the locator, then flush the sink.
    ///
    /// Held-back term definitions are written first, and a commit is written
    /// unless the last frame is one, so the index covers a committed prefix.
    /// The index states the statistics and content digest of the fold the
    /// writer mirrored, labelled here under `limit` and `capacity`. The closed
    /// segment is servable by sparse access and its claims verify under a
    /// whole read. Take the sink with [`Self::into_inner`].
    ///
    /// Takes `&mut self` so that an append after the close is refused with a
    /// typed error rather than made impossible by ownership.
    ///
    /// # Errors
    /// Returns [`SegmentWriteError::ClosingIndexAbsent`] for a writer not
    /// opened by a `new_indexed` constructor, [`SegmentWriteError::Closed`]
    /// when already closed, a labelling refusal, or a range, allocation or
    /// sink error. A refusal before the index is written leaves the segment
    /// open; a sink error prevents further appends.
    pub fn close_indexed(
        &mut self,
        limit: Limit,
        capacity: &mut LabellingCapacity<'_>,
    ) -> Result<(), SegmentWriteError> {
        self.close_retained(limit, capacity)
    }

    /// Whether [`Self::close_indexed`] has closed the segment.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.retained().is_some_and(retained::Retained::is_closed)
    }

    fn retained(&self) -> Option<&retained::Retained> {
        self.index.as_ref()?.retained.as_ref()
    }

    fn retained_mut(&mut self) -> Option<&mut retained::Retained> {
        self.index.as_mut()?.retained.as_mut()
    }

    pub(super) fn ensure_open(&self) -> Result<(), SegmentWriteError> {
        self.retained()
            .map_or(Ok(()), retained::Retained::ensure_open)
    }

    fn open_live(
        sink: W,
        parity: Box<Recorder>,
        index: Option<Box<index::IndexObservations>>,
    ) -> io::Result<Self> {
        let mut writer = Self::open(sink, Some(parity), index, Some(Profile::Stream), None)?;
        writer.live_interval = Some(0);
        Ok(writer)
    }

    pub(in crate::v2) fn new_roll_set(
        sink: W,
        lineage: Option<Lineage<&Digest>>,
    ) -> io::Result<Self> {
        Self::open_with(
            sink,
            None,
            None,
            SegmentDeclaration {
                profile: Some(Profile::RollSet),
                canonical: None,
                lineage,
            },
            None,
        )
    }

    fn open(
        sink: W,
        parity: Option<Box<Recorder>>,
        index: Option<Box<index::IndexObservations>>,
        profile: Option<Profile>,
        canonical: Option<CanonicalForm>,
    ) -> io::Result<Self> {
        let compression = canonical
            .map(|_| FrameCompression::level(CANONICAL_LEVEL))
            .transpose()
            .map_err(io::Error::other)?;
        Self::open_with(
            sink,
            parity,
            index,
            SegmentDeclaration {
                profile,
                canonical,
                lineage: None,
            },
            compression,
        )
    }

    fn open_with(
        mut sink: W,
        mut parity: Option<Box<Recorder>>,
        mut index: Option<Box<index::IndexObservations>>,
        declaration: SegmentDeclaration<'_>,
        compression: Option<FrameCompression>,
    ) -> io::Result<Self> {
        let SegmentDeclaration {
            profile,
            canonical,
            lineage,
        } = declaration;
        let compression = compression.map(FrameCompression::encoder);
        let mut hasher = Hasher::new_derive_key(HEADER_CONTEXT);
        let mut length = 0;
        super::header::write_header(
            &mut HashingWriter {
                sink: &mut RecordingWriter {
                    sink: &mut sink,
                    recorder: parity.as_deref_mut(),
                    length: Some(&mut length),
                },
                hasher: &mut hasher,
            },
            profile,
            canonical,
            lineage,
        )?;
        let head = *hasher.finalize().as_bytes();
        if let Some(parity) = &mut parity {
            parity.set_opener(head);
        }
        if let Some(index) = &mut index {
            index.record_length(length)?;
        }
        Ok(Self {
            sink,
            head: Some(head),
            opener: head,
            range: Range::new(&head),
            term_base: 0,
            live: None,
            parity,
            index,
            compression,
            distribution: profile == Some(Profile::Dist),
            flush_frames: false,
            live_interval: None,
            positions: positions::Positions::new(length),
            reuse: None,
            summaries: super::summary::Intervals::default(),
        })
    }

    /// Start a segment, as [`Self::new`], that writes a repeated payload as a
    /// reference to its first occurrence (P1 §3.1a).
    ///
    /// The election precedes the opener, which declares registry version
    /// three, the first that holds `stored_reference`. An ordinary frame of a
    /// type among 1 to 11 and 13 whose decoded bytes, at least the
    /// compression threshold of 64, equal those of an earlier direct frame of
    /// the same type in this segment, held by the bounded index of `reuse`,
    /// stores only that frame's ordinary position. Every content record,
    /// decoded length, payload digest and identifier is the one the direct
    /// form has, so the segment reads to the same fold, chain and commits. A
    /// reference discloses the reuse and its distance, and every frame of the
    /// segment shares one disclosure audience. A frame read alone at a
    /// recorded position cannot resolve its reference. Compression from
    /// [`Self::compressed`] applies to the direct frames.
    ///
    /// # Errors
    /// Returns an error if allocation or the header write fails. The reuse
    /// index is allocated before the opener, so its refusal writes nothing.
    pub fn new_reusing(sink: W, reuse: PayloadReuse) -> Result<Self, SegmentWriteError> {
        let index = reuse::ReuseIndex::boxed(reuse)?;
        Ok(Self::open(sink, None, None, None, None)?.with_reuse(index))
    }

    /// Start a segment with the parity of [`Self::new_with_parity`] and the
    /// payload references of [`Self::new_reusing`].
    ///
    /// Parity frames are never referenced and do not count in a reference's
    /// ordinary position; each span's parity covers the stored bytes.
    ///
    /// # Errors
    /// Returns an error if allocation or the header write fails. Every
    /// allocation precedes the opener, so its refusal writes nothing.
    pub fn new_with_parity_reusing(
        sink: W,
        reuse: PayloadReuse,
    ) -> Result<Self, SegmentWriteError> {
        let index = reuse::ReuseIndex::boxed(reuse)?;
        let parity = try_boxed(Recorder::new()?).map_err(io::Error::other)?;
        Ok(Self::open(sink, Some(parity), None, None, None)?.with_reuse(index))
    }

    /// Start a live stream, as [`Self::new_live`], with the payload
    /// references of [`Self::new_reusing`].
    ///
    /// # Errors
    /// Returns an error if allocation or the header write fails. Every
    /// allocation precedes the opener, so its refusal writes nothing.
    pub fn new_live_reusing(sink: W, reuse: PayloadReuse) -> Result<Self, SegmentWriteError> {
        let index = reuse::ReuseIndex::boxed(reuse)?;
        let parity = try_boxed(Recorder::new()?).map_err(io::Error::other)?;
        Ok(Self::open_live(sink, parity, None)?.with_reuse(index))
    }

    /// Elect payload reuse, as [`Self::new_reusing`], before the first frame.
    ///
    /// # Errors
    /// Returns [`SegmentWriteError::ReuseElection`] after the first frame, or the
    /// allocator's refusal of the filter.
    pub fn reusing_payloads(mut self, reuse: PayloadReuse) -> Result<Self, SegmentWriteError> {
        if self.range.count().get() != 1 || self.head != Some(self.opener) {
            return Err(SegmentWriteError::ReuseElection);
        }
        self.reuse = Some(reuse::ReuseIndex::boxed(reuse)?);
        Ok(self)
    }

    /// Install a reuse index prepared before this fresh registry three
    /// opener was written.
    fn with_reuse(mut self, index: Box<reuse::ReuseIndex>) -> Self {
        self.reuse = Some(index);
        self
    }

    /// The work of the payload reuse index, when reuse is elected.
    #[must_use]
    pub fn reuse_counters(&self) -> Option<ReuseCounters> {
        self.reuse.as_deref().map(reuse::ReuseIndex::counters)
    }

    /// The bytes the payload reuse index and its filter retain, when reuse is
    /// elected.
    #[must_use]
    pub fn reuse_retained(&self) -> Option<ReuseRetained> {
        self.reuse.as_deref().map(reuse::ReuseIndex::retained)
    }

    /// Store each eligible frame payload as one zstd frame at the level
    /// `compression` selects.
    ///
    /// Applies to every frame appended afterwards. A payload of at least 64
    /// bytes that saves more than 16 bytes is stored compressed; every other
    /// payload, every parity frame and every empty payload is stored plain.
    /// The compressor and its buffers are held for the writer's lifetime, so
    /// the per-frame cost is the compression work. The segment reads to the
    /// same fold as its uncompressed equivalent.
    #[must_use]
    pub fn compressed(mut self, compression: FrameCompression) -> Self {
        self.compression = Some(compression.encoder());
        self
    }

    fn from_opener(sink: W, opener: Digest, index: Box<index::IndexObservations>) -> Self {
        let mut writer = Self::after_opener(sink, opener, 0);
        writer.index = Some(index);
        writer.flush_frames = true;
        writer
    }

    fn after_opener(sink: W, opener: Digest, at: u64) -> Self {
        Self {
            sink,
            head: Some(opener),
            opener,
            range: Range::new(&opener),
            term_base: 0,
            live: None,
            parity: None,
            index: None,
            compression: None,
            distribution: false,
            flush_frames: false,
            live_interval: None,
            positions: positions::Positions::new(at),
            reuse: None,
            summaries: super::summary::Intervals::default(),
        }
    }

    fn replace_sink<V>(self, sink: V) -> (W, SegmentWriter<V>) {
        let Self {
            sink: previous,
            head,
            opener,
            range,
            term_base,
            live,
            parity,
            index,
            compression,
            distribution,
            flush_frames,
            live_interval,
            positions,
            reuse,
            summaries,
        } = self;
        (
            previous,
            SegmentWriter {
                sink,
                head,
                opener,
                range,
                term_base,
                live,
                parity,
                index,
                compression,
                distribution,
                flush_frames,
                live_interval,
                positions,
                reuse,
                summaries,
            },
        )
    }

    /// Record the position of every frame this writer appends, parity frames
    /// included.
    ///
    /// Each position's offset has the origin of [`Self::position`]. Positions
    /// accumulate until [`Self::take_frame_positions`] drains them. A writer
    /// that does not record keeps no positions.
    #[must_use]
    pub fn recording_positions(mut self) -> Self {
        self.record_positions();
        self
    }

    /// Start recording frame positions, as [`Self::recording_positions`].
    ///
    /// Call this on the writer a staged append hands to its frame callback
    /// before appending, to record the frames written inside the callback;
    /// those positions take the origin of [`Self::position`] when the staged
    /// write lands, and the returned writer holds them until drained.
    pub fn record_positions(&mut self) {
        self.positions.enable();
    }

    /// The file offset at which the next frame starts.
    ///
    /// For [`Self::new`], [`Self::new_with_parity`] and [`Self::new_live`]
    /// the offset counts from the first byte the constructor wrote, which is
    /// the segment's first byte. For a writer from an append constructor it
    /// is the absolute offset in the file, after the filler, the opener and
    /// any initial frames, as the append's reported end places them.
    #[must_use]
    pub const fn position(&self) -> u64 {
        self.positions.offset()
    }

    /// Drain the positions of the frames appended since the last call, in
    /// append order.
    ///
    /// One call can emit several frames: the frame itself, parity for a
    /// completed span, a cadence commit, and, on a writer with a term table, a
    /// held-back terms frame. A call that interns a term may write that terms
    /// frame, and a call that writes rows or a commit writes it first.
    /// Returns `None` unless
    /// [`Self::recording_positions`] or [`Self::record_positions`] was called.
    /// Each position's offset has the origin of [`Self::position`] and equals
    /// the offset and length a whole read of the finished file assigns to the
    /// same frame.
    pub fn take_frame_positions(&mut self) -> Option<Vec<FramePosition>> {
        self.positions.take()
    }

    /// The head of the complete segment while the writer can still append.
    #[must_use]
    pub const fn head(&self) -> Option<&Digest> {
        self.head.as_ref()
    }

    /// Recover the sink at its current position.
    #[must_use]
    pub fn into_inner(self) -> W {
        self.sink
    }

    /// Append a whole blob and return its unit digest.
    ///
    /// The optional media type is an opaque label.
    ///
    /// # Errors
    /// Returns a range or sink error. A sink error prevents further appends.
    pub fn add_blob(
        &mut self,
        bytes: &[u8],
        media_type: Option<&str>,
    ) -> Result<Digest, SegmentWriteError> {
        let digest = unit_digest(bytes);
        self.append(FrameType::Blob, bytes, |output| {
            write_blob_content(output, &digest, media_type)
        })?;
        self.retain_blob(ValueName::of(bytes), true, media_type)?;
        Ok(digest)
    }

    /// Append a whole blob given as the concatenation of `parts`, and return
    /// its unit digest. The frame is byte-identical to [`Self::add_blob`] over
    /// the concatenated bytes.
    ///
    /// With compression and payload reuse off, the parts are streamed: each
    /// is hashed and then written in turn, so the blob is never joined in
    /// memory and the writer holds only the parts the caller already owns.
    /// With compression on, the codec encodes the whole payload at once, and
    /// with reuse elected, the payload is compared with earlier ones, so the
    /// parts are gathered into one buffer and this method then behaves as
    /// [`Self::add_blob`].
    ///
    /// The iterator is walked twice on the streamed path, once for the unit
    /// and payload digests and once to write, so it must yield the same parts
    /// both times.
    ///
    /// # Errors
    /// Returns a range or sink error. A sink error prevents further appends.
    pub fn add_blob_parts<'a>(
        &mut self,
        parts: impl IntoIterator<Item = &'a [u8]> + Clone,
        media_type: Option<&str>,
    ) -> Result<Digest, SegmentWriteError> {
        if self.compression.is_some() || self.reuse.is_some() {
            let mut gathered = Vec::new();
            for part in parts {
                gathered.try_reserve(part.len()).map_err(io::Error::other)?;
                gathered.extend_from_slice(part);
            }
            return self.add_blob(&gathered, media_type);
        }
        let length: u64 = parts
            .clone()
            .into_iter()
            .map(|part| part.len() as u64)
            .sum();
        let digest = unit_digest_parts(parts.clone());
        let payload = payload_digest_parts(parts.clone());
        self.check_distribution_size(FrameType::Blob, FrameField::DecodedLength, length)?;
        self.append_stored(
            FrameType::Blob,
            parts,
            length,
            &payload,
            StoredForm::Plain,
            |output| write_blob_content(output, &digest, media_type),
        )?;
        self.retain_blob(ValueName { digest, length }, true, media_type)?;
        Ok(digest)
    }

    /// Append a blob declaration whose bytes are supplied outside this frame.
    ///
    /// The name must describe the external bytes. Returns the new frame
    /// identifier.
    ///
    /// # Errors
    /// Returns a range or sink error. A sink error prevents further appends.
    pub fn add_external_blob(
        &mut self,
        name: ValueName,
        media_type: Option<&str>,
    ) -> Result<Digest, SegmentWriteError> {
        // Only external content can grow unbounded in the ordinary canonical
        // frames. Count the same encoding without retaining the media bytes.
        if self.distribution {
            let mut length = 0;
            write_external_content(
                &mut RecordingWriter {
                    sink: &mut io::sink(),
                    recorder: None,
                    length: Some(&mut length),
                },
                name,
                media_type,
            )?;
            self.check_distribution_size(FrameType::External, FrameField::Content, length)?;
        }
        let identifier = self.append(FrameType::External, &[], |output| {
            write_external_content(output, name, media_type)
        })?;
        self.retain_blob(name, false, media_type)?;
        Ok(identifier)
    }

    /// Commit the prefix through the current head and return the new frame identifier.
    ///
    /// # Errors
    /// Returns a range or sink error. A sink error prevents further appends.
    pub fn add_commit(&mut self) -> Result<Digest, SegmentWriteError> {
        self.flush_pending_terms()?;
        let count = self.range.count().get() - 1;
        let root = self.range.root();
        self.append(FrameType::Commit, &[], |output| {
            write_commit_content(output, count, &root)
        })
    }

    /// Mirror a written blob declaration. The frame is written, so a failure
    /// to mirror it prevents further appends.
    fn retain_blob(
        &mut self,
        name: ValueName,
        present: bool,
        media_type: Option<&str>,
    ) -> Result<(), SegmentWriteError> {
        if let Some(retained) = self.retained_mut()
            && let Err(error) = retained.blob(name, present, media_type)
        {
            self.head = None;
            return Err(error.into());
        }
        Ok(())
    }

    fn append_chunk(&mut self, bytes: &[u8], digest: &Digest) -> Result<Digest, SegmentWriteError> {
        self.append(FrameType::Chunk, bytes, |output| {
            head::write_head(output, head::ARRAY, 1)?;
            head::write_bytes(output, digest)
        })
    }

    fn append(
        &mut self,
        frame_type: FrameType,
        payload: &[u8],
        content: impl FnOnce(&mut HashingWriter<'_, RecordingWriter<'_, W>>) -> io::Result<()>,
    ) -> Result<Digest, SegmentWriteError> {
        self.check_distribution_size(frame_type, FrameField::DecodedLength, payload.len() as u64)?;
        let digest = payload_digest(payload);
        let prepared = match self.reuse.as_deref_mut() {
            Some(index) => match index.lookup(frame_type, &digest, payload) {
                reuse::Lookup::Reference(target) => {
                    let result = self.append_stored(
                        frame_type,
                        core::iter::empty(),
                        payload.len() as u64,
                        &digest,
                        StoredForm::Reference(target),
                        content,
                    );
                    if result.is_ok()
                        && let Some(index) = self.reuse.as_deref_mut()
                    {
                        index.count_reused(payload.len());
                    }
                    return result;
                }
                reuse::Lookup::Prepare => index
                    .prepare(frame_type, &digest, payload)
                    .map_err(io::Error::other)?,
                reuse::Lookup::Direct => None,
            },
            None => None,
        };
        let position = self.range.count().get() - 1;
        let compressed = match &mut self.compression {
            Some(encoder) if payload.len() >= COMPRESSION_THRESHOLD => {
                let stored = encoder.compress(payload);
                if storage::use_compressed(&stored, payload) {
                    Some(stored)
                } else {
                    encoder.recycle(stored);
                    None
                }
            }
            _ => None,
        };
        let result = self.append_stored(
            frame_type,
            core::iter::once(payload),
            payload.len() as u64,
            &digest,
            compressed.as_deref().into(),
            content,
        );
        if let (Some(encoder), Some(stored)) = (&mut self.compression, compressed) {
            encoder.recycle(stored);
        }
        if result.is_ok()
            && let (Some(index), Some(prepared)) = (self.reuse.as_deref_mut(), prepared)
        {
            index.insert(prepared, position);
        }
        result
    }

    /// Checks and appends one frame whose stored form is `compressed`, or
    /// `payload` itself when `compressed` is `None`. The caller keeps
    /// ownership of the compressed buffer so it is recycled on every path.
    fn append_stored<'a, P>(
        &mut self,
        frame_type: FrameType,
        parts: P,
        length: u64,
        digest: &Digest,
        stored: StoredForm<'_>,
        content: impl FnOnce(&mut HashingWriter<'_, RecordingWriter<'_, W>>) -> io::Result<()>,
    ) -> Result<Digest, SegmentWriteError>
    where
        P: IntoIterator<Item = &'a [u8]>,
    {
        if let StoredForm::Compressed(compressed) = stored
            && !matches_zstd_header(length, compressed)
        {
            return Err(
                io::Error::other("GTS compression produced an incompatible zstd header").into(),
            );
        }
        let stored_length = match stored {
            StoredForm::Plain => length,
            StoredForm::Compressed(compressed) => compressed.len() as u64,
            StoredForm::Reference(_) => 0,
        };
        self.check_distribution_size(frame_type, FrameField::Payload, stored_length)?;
        // This ordinary path has a one-byte empty signatures array. Parity is
        // independently bounded by the fixed geometry and bypasses this path.
        self.append_with(frame_type, |sink, predecessor| {
            let identifier = write_stored_frame_parts(
                sink,
                predecessor,
                frame_type,
                parts,
                length,
                digest,
                stored,
                content,
            )?;
            head::write_head(sink, head::ARRAY, 0)?;
            Ok(identifier)
        })
    }

    fn check_distribution_size(
        &self,
        frame_type: FrameType,
        field: FrameField,
        length: u64,
    ) -> Result<(), SegmentWriteError> {
        if self.distribution && length > DIST_SIZE_CEILING {
            return Err(SegmentWriteError::DistributionSize {
                frame_type,
                field,
                length,
            });
        }
        Ok(())
    }

    fn append_head(&self) -> Result<Digest, SegmentWriteError> {
        if self.range.count().get() == u64::MAX {
            return Err(SegmentWriteError::RangeFull(RangeFull));
        }
        self.head.ok_or(SegmentWriteError::IncompleteFrame)
    }

    fn append_with(
        &mut self,
        frame_type: FrameType,
        write: impl FnOnce(&mut RecordingWriter<'_, W>, &Digest) -> io::Result<Digest>,
    ) -> Result<Digest, SegmentWriteError> {
        let predecessor = self.append_head()?;
        if let Some(index) = &self.index
            && let Some(retained) = &index.retained
        {
            if frame_type == FrameType::Pack && index.structural {
                // The structural close records pack membership without
                // making any claim about the retained blob fold.
                retained.ensure_open()?;
            } else {
                retained.admit(frame_type)?;
            }
        }
        let code = Some(u64::from(frame_type as u8));
        if let Some(index) = &mut self.index {
            index.runs.reserve_next(code).map_err(io::Error::other)?;
        }
        self.positions.reserve()?;
        self.head = None;
        let mut length = 0;
        let identifier = write(
            &mut RecordingWriter {
                sink: &mut self.sink,
                recorder: self.parity.as_deref_mut(),
                length: Some(&mut length),
            },
            &predecessor,
        )?;
        self.positions.note(frame_type, length)?;
        if self.flush_frames {
            self.sink.flush()?;
        }
        if let Some(index) = &mut self.index {
            index.record_length(length)?;
            index.runs.record(code);
        }
        if let Some(parity) = &mut self.parity {
            for span in parity.drain() {
                self.positions.reserve()?;
                let written = write_parity(
                    &mut self.sink,
                    self.index.as_deref_mut(),
                    &identifier,
                    &span,
                )?;
                self.positions.note(FrameType::Parity, written)?;
            }
        }
        self.range
            .append(&identifier)
            .map_err(SegmentWriteError::RangeFull)?;
        self.head = Some(identifier);
        if let Some(interval) = &mut self.live_interval {
            if frame_type == FrameType::Commit {
                *interval = 0;
            } else {
                *interval += 1;
                if *interval == super::profile::COMMIT_CADENCE
                    && let Err(error) = self.add_commit()
                {
                    // The frame is written but its cadence commit is not:
                    // refuse further appends rather than skip the commit.
                    self.head = None;
                    return Err(error);
                }
            }
        }
        Ok(identifier)
    }
}

#[cfg(test)]
pub(super) fn close_test_span(file: &mut Vec<u8>, opener: &Digest) -> u64 {
    let mut recorder = Recorder::new_closing().unwrap();
    recorder.set_opener(*opener);
    recorder.record(file).unwrap();
    let span = recorder.finish_closing().unwrap().unwrap();
    write_parity(file, None, opener, &span).unwrap();
    span.payload.len() as u64
}

fn write_parity(
    sink: &mut impl Write,
    index: Option<&mut index::IndexObservations>,
    anchor: &Digest,
    span: &EncodedParity,
) -> io::Result<u64> {
    let mut length = 0;
    write_frame(
        &mut RecordingWriter {
            sink,
            recorder: None,
            length: Some(&mut length),
        },
        anchor,
        FrameType::Parity,
        &span.payload,
        |output| {
            head::write_head(output, head::ARRAY, 5)?;
            head::write_head(output, head::UNSIGNED, GEOMETRY_ONE)?;
            head::write_head(output, head::UNSIGNED, span.first)?;
            head::write_head(output, head::UNSIGNED, span.end)?;
            head::write_bytes(output, anchor)?;
            head::write_bytes(output, &span.table)
        },
    )?;
    if let Some(index) = index {
        index.record_length(length)?;
    }
    Ok(length)
}

fn write_external_content(
    output: &mut impl Write,
    name: ValueName,
    media_type: Option<&str>,
) -> io::Result<()> {
    head::write_head(output, head::ARRAY, 3)?;
    head::write_head(output, head::ARRAY, 2)?;
    head::write_head(output, head::UNSIGNED, BLAKE3_256)?;
    head::write_bytes(output, &name.digest)?;
    head::write_head(output, head::UNSIGNED, name.length)?;
    write_option(output, media_type, head::write_text)
}

fn write_commit_content(output: &mut impl Write, count: u64, root: &Digest) -> io::Result<()> {
    head::write_head(output, head::ARRAY, 2)?;
    head::write_head(output, head::UNSIGNED, count)?;
    head::write_bytes(output, root)
}

fn write_frame<W: Write>(
    sink: &mut W,
    predecessor: &Digest,
    frame_type: FrameType,
    payload: &[u8],
    content: impl FnOnce(&mut HashingWriter<'_, W>) -> io::Result<()>,
) -> io::Result<Digest> {
    let identifier = write_frame_body(sink, predecessor, frame_type, payload, content)?;
    head::write_head(sink, head::ARRAY, 0)?;
    Ok(identifier)
}

fn write_frame_body<W: Write>(
    sink: &mut W,
    predecessor: &Digest,
    frame_type: FrameType,
    payload: &[u8],
    content: impl FnOnce(&mut HashingWriter<'_, W>) -> io::Result<()>,
) -> io::Result<Digest> {
    write_stored_frame_body(
        sink,
        predecessor,
        frame_type,
        payload,
        StoredForm::Plain,
        content,
    )
}

fn write_stored_frame_body<W: Write>(
    sink: &mut W,
    predecessor: &Digest,
    frame_type: FrameType,
    payload: &[u8],
    stored: StoredForm<'_>,
    content: impl FnOnce(&mut HashingWriter<'_, W>) -> io::Result<()>,
) -> io::Result<Digest> {
    write_stored_frame_parts(
        sink,
        predecessor,
        frame_type,
        core::iter::once(payload),
        payload.len() as u64,
        &payload_digest(payload),
        stored,
        content,
    )
}

/// The storage form of a written frame (P1 §3.1, §3.1a).
#[derive(Clone, Copy)]
enum StoredForm<'a> {
    /// `stored_plain`: the decoded bytes themselves.
    Plain,
    /// `stored_compressed` with these zstd bytes.
    Compressed(&'a [u8]),
    /// `stored_reference` to this ordinary position, with empty bytes.
    Reference(u64),
}

impl<'a> From<Option<&'a [u8]>> for StoredForm<'a> {
    fn from(compressed: Option<&'a [u8]>) -> Self {
        compressed.map_or(Self::Plain, Self::Compressed)
    }
}

/// Write one frame whose payload is the concatenation of `parts`, of
/// `length` bytes in all, with the payload digest `digest`.
#[allow(
    clippy::too_many_arguments,
    reason = "each argument is a distinct frame field"
)]
fn write_stored_frame_parts<'a, W: Write, P>(
    sink: &mut W,
    predecessor: &Digest,
    frame_type: FrameType,
    parts: P,
    length: u64,
    digest: &Digest,
    stored: StoredForm<'_>,
    content: impl FnOnce(&mut HashingWriter<'_, W>) -> io::Result<()>,
) -> io::Result<Digest>
where
    P: IntoIterator<Item = &'a [u8]>,
{
    let flags = [
        0xf4 + u8::from(frame_type.critical()),
        0xf4 + u8::from(frame_type.transparent()),
    ];
    // A code of 24 or more takes the one-byte argument form of its head.
    let code = frame_type as u8;
    let (long, short) = (
        [0x18, code, flags[0], flags[1]],
        [code, flags[0], flags[1], 0],
    );
    let prefix = if code < 24 { &short[..3] } else { &long[..] };
    write_envelope_body(
        sink,
        predecessor,
        prefix,
        parts,
        length,
        digest,
        stored,
        content,
    )
}

/// The blob frame content: the unit digest and the optional media type.
fn write_blob_content<W: Write + ?Sized>(
    output: &mut W,
    digest: &Digest,
    media_type: Option<&str>,
) -> io::Result<()> {
    head::write_head(output, head::ARRAY, 2)?;
    head::write_bytes(output, digest)?;
    write_option(output, media_type, head::write_text)
}

/// Write an envelope whose payload is the concatenation of `parts`, of
/// `length` bytes, streaming each part after the byte-string head.
#[allow(
    clippy::too_many_arguments,
    reason = "each argument is a distinct frame field"
)]
fn write_envelope_body<'a, W: Write, P>(
    sink: &mut W,
    predecessor: &Digest,
    prefix: &[u8],
    parts: P,
    length: u64,
    digest: &Digest,
    stored: StoredForm<'_>,
    content: impl FnOnce(&mut HashingWriter<'_, W>) -> io::Result<()>,
) -> io::Result<Digest>
where
    P: IntoIterator<Item = &'a [u8]>,
{
    let mut hasher = frame_hasher(predecessor);
    head::write_head(sink, head::ARRAY, FRAME_FIELDS as u64)?;
    head::write_head(sink, head::UNSIGNED, FRAME_KIND)?;
    {
        let mut identity = HashingWriter {
            sink,
            hasher: &mut hasher,
        };
        identity.write_all(prefix)?;
        content(&mut identity)?;
        head::write_head(&mut identity, head::UNSIGNED, length)?;
        head::write_bytes(&mut identity, digest)?;
    }
    let identifier = *hasher.finalize().as_bytes();
    write_storage(sink, stored, length, parts)?;
    head::write_bytes(sink, &identifier)?;
    Ok(identifier)
}

fn write_storage<'a>(
    sink: &mut impl Write,
    stored: StoredForm<'_>,
    length: u64,
    parts: impl IntoIterator<Item = &'a [u8]>,
) -> io::Result<()> {
    match stored {
        StoredForm::Compressed(compressed) => {
            const CODEC: NonZeroU64 = NonZeroU64::new(ZSTD).expect("zstd has a registered code");
            head::write_head(sink, head::ARRAY, 3)?;
            head::write_head(sink, head::UNSIGNED, 2)?;
            head::write_head(sink, head::UNSIGNED, CODEC.get())?;
            head::write_bytes(sink, &stored_digest(CODEC, compressed))?;
            head::write_bytes(sink, compressed)?;
        }
        StoredForm::Reference(position) => {
            head::write_head(sink, head::ARRAY, 2)?;
            head::write_head(sink, head::UNSIGNED, 3)?;
            head::write_head(sink, head::UNSIGNED, position)?;
            head::write_head(sink, head::BYTES, 0)?;
        }
        StoredForm::Plain => {
            head::write_head(sink, head::ARRAY, 1)?;
            head::write_head(sink, head::UNSIGNED, 1)?;
            head::write_head(sink, head::BYTES, length)?;
            for part in parts {
                sink.write_all(part)?;
            }
        }
    }
    Ok(())
}

/// Encode the unique three-item segment for this certification payload.
pub(super) fn certification_segment(payload: &[u8]) -> io::Result<Vec<u8>> {
    let header = &super::snapshot::transport::HEADER;
    let opener = purrdf_hash::blake3::derive_key(HEADER_CONTEXT, header);
    let mut out = Buffer::default();
    out.write_all(header)?;
    let id = write_frame(&mut out, &opener, FrameType::Certification, payload, |w| {
        w.write_all(&[0x80])
    })?;
    let mut range = Range::new(&opener);
    range.append(&id).map_err(io::Error::other)?;
    snapshot_commit(&mut out, &id, &range)?;
    Ok(out.0)
}

pub(super) fn write_snapshot_frame<W: Write>(
    sink: &mut W,
    predecessor: &Digest,
    payload: &[u8],
) -> Result<(Digest, Digest), SegmentWriteError> {
    let (digest, identifier) = snapshot_frame_body(sink, predecessor, payload)?;
    sink.write_all(&[0x80])?;
    Ok((digest, identifier))
}

fn snapshot_frame_body(
    sink: &mut impl Write,
    predecessor: &Digest,
    payload: &[u8],
) -> io::Result<(Digest, Digest)> {
    let digest = payload_digest(payload);
    let prefix = [super::snapshot::transport::TYPE, 0xf4, 0xf4];
    let identifier = write_envelope_body(
        sink,
        predecessor,
        &prefix,
        core::iter::once(payload),
        payload.len() as u64,
        &digest,
        StoredForm::Plain,
        |w| w.write_all(&[0x80]),
    )?;
    Ok((digest, identifier))
}

pub(super) fn snapshot_commit(
    sink: &mut impl Write,
    root: &Digest,
    tree: &Range,
) -> io::Result<Digest> {
    write_frame(sink, root, FrameType::Commit, &[], |w| {
        write_commit_content(w, tree.count().get() - 1, &tree.root())
    })
}

#[derive(Default)]
pub(in crate::v2) struct Buffer(Vec<u8>);

/// A staged suffix in its exclusive destination. Validation can borrow both
/// the original prefix and the candidate, and a refusal restores the prefix.
struct UncommittedAppend<'a> {
    archive: &'a mut Vec<u8>,
    prefix_length: usize,
    committed: bool,
}

impl<'a> UncommittedAppend<'a> {
    fn new(archive: &'a mut Vec<u8>) -> Self {
        Self {
            prefix_length: archive.len(),
            archive,
            committed: false,
        }
    }
}

impl Write for UncommittedAppend<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        write_buffer(self.archive, bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for UncommittedAppend<'_> {
    fn drop(&mut self) {
        if !self.committed {
            self.archive.truncate(self.prefix_length);
        }
    }
}

impl Buffer {
    pub(in crate::v2) fn len(&self) -> usize {
        self.0.len()
    }

    pub(in crate::v2) fn into_inner(self) -> Vec<u8> {
        self.0
    }
}

impl Write for Buffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        write_buffer(&mut self.0, bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn write_buffer(buffer: &mut Vec<u8>, bytes: &[u8]) -> io::Result<usize> {
    buffer.try_reserve(bytes.len()).map_err(io::Error::other)?;
    buffer.extend_from_slice(bytes);
    Ok(bytes.len())
}

struct HashingWriter<'a, W> {
    sink: &'a mut W,
    hasher: &'a mut Hasher,
}

impl<W: Write> Write for HashingWriter<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.sink.write_all(bytes)?;
        self.hasher.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.sink.flush()
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::{FrameType, SegmentWriteError, SegmentWriter, head};
    use crate::v2::rdf::unit_digest;
    use crate::v2::{
        ContentError, MalformedReason, RdfFold, ReadCapacity, ReadFailure, ReadGraph, Term, read,
    };

    #[test]
    fn distribution_external_content_refuses_one_byte_over_the_encoded_limit() {
        use super::{DIST_SIZE_CEILING, RecordingWriter, io};
        use crate::v2::{CanonicalForm, FrameField, Profile, ValueName};

        let mut destination = io::sink();
        let mut length = 0;
        let sink = RecordingWriter {
            sink: &mut destination,
            recorder: None,
            length: Some(&mut length),
        };
        let mut writer = SegmentWriter::open(
            sink,
            None,
            None,
            Some(Profile::Dist),
            Some(CanonicalForm::V1),
        )
        .expect("an empty distribution segment can open");
        let prefix_len = writer.sink.length.as_deref().copied();
        let name = ValueName::of(b"");
        // Two array heads, the algorithm, 34 digest bytes, the value length,
        // the two-byte present tag and the five-byte text head take 45 bytes.
        let media = "a".repeat((DIST_SIZE_CEILING - 45 + 1) as usize);
        let error = writer
            .add_external_blob(name, Some(&media))
            .expect_err("encoded content exceeds the distribution ceiling");
        assert!(
            matches!(
                error,
                SegmentWriteError::DistributionSize {
                    frame_type: FrameType::External,
                    field: FrameField::Content,
                    length,
                } if length == DIST_SIZE_CEILING + 1
            ),
            "{error:?}"
        );
        assert_eq!(writer.sink.length.as_deref().copied(), prefix_len);
        writer
            .add_external_blob(name, Some(&media[..media.len() - 1]))
            .expect("encoded content at exactly the distribution ceiling is valid");
        assert!(writer.sink.length.as_deref().copied() > prefix_len);
    }

    #[test]
    fn refused_recipe_observes_units_through_each_naming_commit() {
        use super::blob::{RecipeKind, recipe_content, recipe_payload};
        use crate::v2::{RebuildState, ValueName};

        let mut writer = SegmentWriter::new(Vec::new()).unwrap();
        let first = ValueName::of(b"prefix");
        let later = ValueName::of(b"later");
        writer.append_chunk(b"prefix", &first.digest).unwrap();
        let payload = recipe_payload([first, later].into_iter()).unwrap();
        let name = ValueName::of(b"prefixlater");
        writer
            .append(FrameType::Recipe, &payload.0, |out| {
                recipe_content(out, name, RecipeKind::Blob(None), 2)
            })
            .unwrap();
        let before_unit = writer.add_commit().unwrap();
        writer.append_chunk(b"later", &later.digest).unwrap();
        let after_unit = writer.add_commit().unwrap();

        let bytes = writer.into_inner();
        let capacity = ReadCapacity {
            rebuilt_bytes: 10,
            ..ReadCapacity::default()
        };
        let ReadGraph::Second(file) = read(&bytes, capacity).unwrap() else {
            panic!("expected generation 2");
        };
        let [body] = file.rebuilds.as_slice() else {
            panic!("expected one whole-read recipe result");
        };
        assert_eq!(body.state, RebuildState::Refused { count: 11 });
        assert!(!body.has_all_units);
        for (commit, all_units) in [(before_unit, false), (after_unit, true)] {
            let state = file.read_state(&commit).unwrap().unwrap();
            let [recipe] = state.rebuilds.as_slice() else {
                panic!("expected one state recipe result");
            };
            assert_eq!(recipe.state, body.state);
            assert_eq!(recipe.has_all_units, all_units);
        }
    }

    #[test]
    fn stream_profile_counts_through_a_linked_commit_with_an_invalid_count() {
        use crate::v2::forward::{Event, ResultCursor, Stream};
        use crate::v2::{Profile, ProfileCheck, StreamCheck};

        let mut writer =
            SegmentWriter::open(Vec::new(), None, None, Some(Profile::Stream), None).unwrap();
        for _ in 0..200 {
            writer.add_blob(b"before the invalid commit", None).unwrap();
        }
        let root = writer.range.root();
        writer
            .append(FrameType::Commit, &[], |sink| {
                super::write_commit_content(sink, 199, &root)
            })
            .unwrap();
        for _ in 0..200 {
            writer.add_blob(b"after the invalid commit", None).unwrap();
        }
        writer.add_commit().unwrap();
        let bytes = writer.into_inner();
        let ReadGraph::Second(graph) = read(&bytes, ReadCapacity::default()).unwrap() else {
            panic!("expected a stream profile segment");
        };
        assert_eq!(graph.invalid_commits.len(), 1);
        let [expected] = graph.profile_violations.as_slice() else {
            panic!("the linked but invalid commit must not split the interval");
        };
        assert_eq!(
            expected.check,
            ProfileCheck::Stream(StreamCheck::CommitInterval)
        );
        assert_eq!(expected.position, Some(201));
        assert_eq!(expected.count, Some(401));

        let mut stream = Stream::new(ReadCapacity::default());
        let mut findings = Vec::new();
        for chunk in bytes.chunks(4_093) {
            stream
                .feed(chunk, |event| {
                    if let Event::Profile(finding) = event {
                        findings.push(finding);
                    }
                })
                .unwrap();
        }
        assert_eq!(findings, [*expected]);
        let mut cursor = ResultCursor::default();
        assert!(
            !stream
                .result_delta(true, &mut cursor, |_| {})
                .unwrap()
                .iter()
                .any(|change| {
                    matches!(change, crate::v2::forward::PointChange::Profile { .. })
                })
        );
    }

    #[test]
    fn profile_violation_does_not_change_p7_secure_acceptance() {
        use crate::cose::SigningKeyRef;
        use crate::v2::secure::{Decision, Policy, SecureStream, observe_whole};
        use crate::v2::{HeldKey, Profile, ReadLimits, SignatureInputs};

        let key = crate::cose::composite::SigningKey::from_bytes(&[17; 64]).unwrap();
        let mut writer =
            SegmentWriter::open(Vec::new(), None, None, Some(Profile::Stream), None).unwrap();
        for _ in 0..201 {
            writer.add_blob(b"overlong live interval", None).unwrap();
        }
        writer
            .add_signed_commit_with_mode(
                &[SigningKeyRef::Composite(&key)],
                crate::v2::CompositeSigning::Deterministic,
            )
            .unwrap();
        let bytes = writer.into_inner();

        let ReadGraph::Second(unverified) = read(&bytes, ReadCapacity::default()).unwrap() else {
            panic!("expected a stream profile segment");
        };
        let [finding] = unverified.profile_violations.as_slice() else {
            panic!("the overlong interval must have one profile violation");
        };
        assert_eq!(
            finding.check,
            crate::v2::ProfileCheck::Stream(crate::v2::StreamCheck::CommitInterval)
        );

        let key_id = unverified.signatures[0].checks[0].key_id;
        let public = key.verifying_key().to_bytes();
        let inputs = || {
            SignatureInputs::new(
                vec![key_id],
                vec![HeldKey {
                    key_id,
                    algorithm: 2,
                    public_key: &public,
                }],
            )
        };
        let required = [key_id];
        let algorithms = [2];
        let policy = Policy::strict(&required, &algorithms);
        let checkpoint = policy.issue_checkpoint(&bytes).unwrap();
        let whole = observe_whole(&bytes, ReadLimits::default(), &inputs(), None, policy)
            .unwrap()
            .judge(None, &checkpoint)
            .unwrap();
        let mut stream = SecureStream::new(ReadCapacity::default(), inputs(), None, policy);
        for fragment in bytes.chunks(17) {
            stream.feed(fragment).unwrap();
        }
        let result = stream
            .observe(true)
            .unwrap()
            .judge(None, &checkpoint)
            .unwrap();
        for result in [whole, result] {
            assert_eq!(result.decision, Decision::Accepted);
            assert_eq!(result.findings, []);
        }
    }

    #[test]
    fn invalid_native_role_locates_plain_bytes_and_the_compressed_payload_field() {
        use crate::v2::forward::{Event, Stream};
        use crate::v2::snapshot::{SnapshotWriter, transport::REGISTRY};
        use crate::v2::{FrameField, Header, Item, PayloadBudget};
        use purrdf_zstd::encoding::{
            CompressionLevel, CompressionParameters, compress_with_parameters,
        };
        let opener = SnapshotWriter::new(Vec::new(), 0, 4096)
            .unwrap()
            .into_inner();
        let predecessor = Header::decode(Item::first(&opener).unwrap().unwrap())
            .unwrap()
            .identifier()
            .unwrap();
        for (compressed, role) in [(false, 4), (true, 4), (false, 2), (true, 2)] {
            let mut data = vec![0x82, role, 0x58, 96];
            data.resize(100, 0);
            let params = CompressionParameters::builder(CompressionLevel::Level(3))
                .window_log(26)
                .build()
                .unwrap();
            let stored = compressed.then(|| compress_with_parameters(&data, &params));
            let mut raw = Vec::new();
            super::write_stored_frame_body(
                &mut raw,
                &predecessor,
                FrameType::Snapshot,
                &data,
                stored.as_deref().into(),
                |out| out.write_all(&[0x80]),
            )
            .unwrap();
            raw.push(0x80);
            let frame = Item::first(&raw)
                .unwrap()
                .unwrap()
                .frame()
                .unwrap()
                .unwrap();
            let check = frame
                .check(
                    &predecessor,
                    None,
                    REGISTRY,
                    &mut PayloadBudget::new(ReadCapacity::default().payload),
                )
                .unwrap();
            let payload_start = frame.start(FrameField::Payload);
            let expected = (role == 4).then(|| {
                crate::v2::WireError::new(
                    MalformedReason::UnregisteredValue,
                    if compressed {
                        payload_start
                    } else {
                        payload_start + head::head_len(data.len() as u64) + 1
                    },
                )
            });
            assert_eq!(check.malformed, expected);
            let mut stream = Stream::new(ReadCapacity::default());
            let mut received = Vec::new();
            for part in [opener.as_slice(), raw.as_slice(), opener.as_slice()]
                .concat()
                .chunks(7)
            {
                stream
                    .feed(part, |e| {
                        if let Event::Fold(result) = e {
                            received.push(result.findings.wire);
                        }
                    })
                    .unwrap();
            }
            assert_eq!(received, [expected]);
        }
    }

    fn record_snapshot_member(
        writer: &mut SegmentWriter<Vec<u8>>,
        decoded: usize,
        append: impl FnOnce(&mut SegmentWriter<Vec<u8>>) -> Result<super::Digest, SegmentWriteError>,
    ) -> crate::v2::snapshot::SnapshotMember {
        use crate::v2::snapshot::{SnapshotMember, SnapshotOccurrence};
        let predecessor = *writer.head().unwrap();
        let start = writer.sink.len() as u64;
        let position = writer.range.count().get();
        let identifier = append(writer).unwrap();
        SnapshotMember {
            frame: SnapshotOccurrence {
                start,
                encoded: writer.sink.len() as u64 - start,
                decoded: decoded as u64,
                segment: 0,
                position,
                predecessor,
                identifier,
            },
            member: None,
        }
    }

    fn snapshot_recipe(
        writer: &mut SegmentWriter<Vec<u8>>,
        object: crate::v2::ValueName,
        units: &[crate::v2::ValueName],
    ) -> crate::v2::snapshot::SnapshotMember {
        use super::blob::{RecipeKind, recipe_content, recipe_payload};
        let payload = recipe_payload(units.iter().copied()).unwrap();
        record_snapshot_member(writer, payload.0.len(), |w| {
            w.append(FrameType::Recipe, &payload.0, |out| {
                recipe_content(out, object, RecipeKind::Blob(None), units.len() as u64)
            })
        })
    }

    #[test]
    fn prefetch_charges_the_two_recipe_units_covering_the_logical_suffix_once() {
        use crate::v2::ValueName;
        use crate::v2::snapshot::{
            BootstrapRead, DeclaredSnapshot, SnapshotBounds, SnapshotError, SnapshotReader,
            SnapshotStorage,
        };
        let file =
            include_bytes!("../../tests/fixtures/v2/proposals/snapshot-publication/standalone.bin");
        let (prefix, suffix) = file.split_at(file.len() - 429);
        let (first, last) = suffix.split_at(215);
        let chunks = [prefix, first, last];
        let names = chunks.map(ValueName::of);
        let mut writer = SegmentWriter::new(Vec::new()).unwrap();
        let members = chunks.map(|bytes| {
            record_snapshot_member(&mut writer, bytes.len(), |w| {
                w.append_chunk(bytes, &ValueName::of(bytes).digest)
            })
        });
        let object = ValueName::of(file);
        let decl = snapshot_recipe(&mut writer, object, &names);
        let bytes = writer.into_inner();
        let pin = purrdf_hash::hex::decode_32(
            "a8ea776382458f27ddbe0fc3c0557692f585a6c05198076fc8e5dcd6b5da6ae6",
        )
        .unwrap();
        for (method, range_output, requests, succeeds) in [
            (BootstrapRead::Prefetch, 429, 3, true),
            (BootstrapRead::Prefetch, 428, 4, true),
            (BootstrapRead::Exact, 429, 3, false),
            (BootstrapRead::Exact, 429, 4, true),
        ] {
            let mut callbacks = Vec::new();
            let source = DeclaredSnapshot::new(
                object,
                decl,
                bytes.len() as u64,
                None,
                |storage, at, out: &mut [u8]| {
                    assert_eq!(storage, SnapshotStorage::Carrier);
                    callbacks.push((at, out.len() as u64));
                    out.copy_from_slice(&bytes[at as usize..at as usize + out.len()]);
                    Ok(Some(out.len()))
                },
                |unit| names.iter().position(|&n| n == unit).map(|i| members[i]),
            );
            let limits = SnapshotBounds {
                blocks: 8,
                requests,
                per_request: 420,
                physical: 4096,
                range_output,
                per_frame: 4096,
                decoded: 8192,
                per_encoded_frame: 4096,
            };
            let mut reader = SnapshotReader::new(object.length, limits, source);
            let result = reader.open(method, Some(pin));
            let actual_requests = reader.traffic().requests;
            assert_eq!(
                result.as_ref().is_ok(),
                succeeds,
                "{method:?}, {callbacks:?}"
            );
            if succeeds {
                assert_eq!(result.unwrap().publication(), pin);
            } else {
                assert!(matches!(result, Err(SnapshotError::Capacity)));
            }
            let sequence = if method == BootstrapRead::Prefetch && range_output == 429 {
                vec![decl, members[1], members[2]]
            } else {
                vec![decl, members[2], members[1], members[2]]
            };
            assert_eq!(
                callbacks,
                sequence
                    .iter()
                    .take(requests as usize)
                    .map(|m| (m.frame.start, m.frame.encoded))
                    .collect::<Vec<_>>()
            );
            assert_eq!(actual_requests, requests);
        }
    }

    #[test]
    fn ranges_at_a_long_recipes_final_boundary_resolve_only_their_units() {
        use crate::v2::ValueName;
        use crate::v2::snapshot::{
            DeclaredSnapshot, SnapshotBounds, SnapshotRangeInput, SnapshotStorage, SnapshotTraffic,
        };
        const PREFIX: usize = 4096;
        let mut writer = SegmentWriter::new(Vec::new()).unwrap();
        let prefix = ValueName::of(b"ab");
        writer.append_chunk(b"ab", &prefix.digest).unwrap();
        let mut names = vec![prefix; PREFIX];
        let mut units = Vec::new();
        let mut original = b"ab".repeat(PREFIX);
        for bytes in [b"cd", b"ef"] {
            let name = ValueName::of(bytes);
            units.push(record_snapshot_member(&mut writer, bytes.len(), |w| {
                w.append_chunk(bytes, &name.digest)
            }));
            names.push(name);
            original.extend_from_slice(bytes);
        }
        let object = ValueName::of(&original);
        let declaration = snapshot_recipe(&mut writer, object, &names);
        let start = declaration.frame.start;
        let file = writer.into_inner();
        let mut resolved = Vec::new();
        let mut fetched = Vec::new();
        let mut source = DeclaredSnapshot::new(
            object,
            declaration,
            file.len() as u64,
            None,
            |storage, at, out: &mut [u8]| {
                assert_eq!(storage, SnapshotStorage::Carrier);
                fetched.push(at);
                out.copy_from_slice(&file[at as usize..at as usize + out.len()]);
                Ok(Some(out.len()))
            },
            |unit| {
                resolved.push(unit);
                names[PREFIX..]
                    .iter()
                    .position(|&n| n == unit)
                    .map(|index| units[index])
            },
        );
        let limits = SnapshotBounds {
            blocks: 8,
            requests: 8,
            physical: 1 << 20,
            per_request: 1 << 20,
            range_output: 3,
            decoded: 1 << 20,
            per_encoded_frame: 1 << 20,
            per_frame: 1 << 20,
        };
        let mut traffic = SnapshotTraffic::default();
        let end = object.length;
        assert!(matches!(
            source.range(0, end, limits, &mut traffic),
            Err(crate::v2::snapshot::SnapshotError::Capacity)
        ));
        assert_eq!(traffic, SnapshotTraffic::default());
        assert_eq!(
            source.range(end - 2, 2, limits, &mut traffic).unwrap(),
            b"ef"
        );
        assert_eq!(
            source.range(end - 3, 3, limits, &mut traffic).unwrap(),
            b"def"
        );
        assert_eq!(
            resolved,
            [names[PREFIX + 1], names[PREFIX], names[PREFIX + 1]]
        );
        assert_eq!(
            fetched,
            [
                start,
                units[1].frame.start,
                units[0].frame.start,
                units[1].frame.start
            ]
        );
    }

    #[test]
    fn committed_extraction_checks_each_recipe_after_inline_output() {
        use super::blob::{RecipeKind, recipe_content, recipe_payload};
        use crate::v2::ValueName;
        use crate::v2::forward::{BlobArchiveError, RecipeReplayError, read_committed_blob};
        use std::{io::Cursor, num::NonZeroUsize};

        let name = ValueName::of(b"xxx");
        let unit = ValueName::of(b"x");
        let pair = ValueName::of(b"xx");
        let missing = ValueName::of(b"yy");
        let wrong_length = ValueName { length: 2, ..unit };
        for (last_unit, rebuilt_bytes) in [(pair, 6), (missing, 6), (wrong_length, 6), (pair, 3)] {
            let mut writer = SegmentWriter::new(Vec::new()).unwrap();
            writer.add_blob(b"xxx", None).unwrap();
            writer.add_blob(b"x", None).unwrap();
            writer.add_blob(b"xx", None).unwrap();
            for second in [pair, last_unit] {
                let payload = recipe_payload([unit, second].into_iter()).unwrap();
                writer
                    .append(FrameType::Recipe, &payload.0, |output| {
                        recipe_content(output, name, RecipeKind::Blob(None), 2)
                    })
                    .unwrap();
            }
            writer.add_commit().unwrap();
            let mut output = Vec::new();
            let result = read_committed_blob(
                writer.into_inner().as_slice(),
                Cursor::new(Vec::new()),
                &mut output,
                name,
                ReadCapacity {
                    rebuilt_bytes,
                    ..ReadCapacity::default()
                },
                NonZeroUsize::new(3).unwrap(),
                &mut [0; 2],
            );
            if last_unit == missing {
                assert!(matches!(result, Err(BlobArchiveError::Replay(cause))
                    if matches!(*cause, RecipeReplayError::Missing(unit) if unit == missing)));
            } else if last_unit == wrong_length {
                assert!(matches!(result, Err(BlobArchiveError::Replay(cause))
                    if matches!(*cause, RecipeReplayError::Verification(ReadFailure::UnitLength(unit)) if unit == wrong_length)));
            } else if rebuilt_bytes == 3 {
                assert!(matches!(result, Err(BlobArchiveError::Stream(cause))
                    if matches!(*cause, ReadFailure::RebuildCapacity(unit) if unit == name)));
            } else {
                assert_eq!(result.unwrap(), name);
            }
            assert_eq!(output, b"xxx");
        }
    }

    #[test]
    fn annotations_compare_written_references_before_rebuilding_values() {
        let digest = unit_digest(b"x");
        for kind in [5, 7] {
            for second_length in [1, 2] {
                let mut writer = SegmentWriter::new(Vec::new()).unwrap();
                let mut fold = RdfFold::default();
                fold.intern_term(Term::Iri("http://example.org/p".into()))
                    .unwrap();
                writer.add_rdf(&fold).unwrap();

                // One block of two references with the same digest. Neither
                // value is declared. For lexical references, both forms
                // select the same datatype IRI.
                let block = if kind == 5 { 0x86 } else { 0x83 };
                let mut payload = vec![0x82, 0x81, block, kind, 0x82];
                for _ in 0..2 {
                    head::write_bytes(&mut payload, &digest).unwrap();
                }
                payload.extend_from_slice(&[0x82, 1, second_length]);
                if kind == 5 {
                    payload.extend_from_slice(&[0x82, 1, 1, 0x82, 0, 0, 0x80]);
                }
                payload.push(0x80);
                writer
                    .append(FrameType::Terms, &payload, |output| {
                        output.write_all(&[0x84, 1, 0x81, 0x82, kind, 2, 2, 1])
                    })
                    .unwrap();

                // Two rows in the default graph. The object IDs differ and
                // every other column is the same.
                let rows = [
                    0x85, 0x81, 0x82, 0x81, 1, 2, 0x82, 0, 0, 0x82, 0, 0, 0x82, 1, 1, 0x82, 1, 0,
                ];
                writer
                    .append(FrameType::Annotations, &rows, |output| {
                        output.write_all(&[0x82, 2, 2])
                    })
                    .unwrap();
                writer.add_commit().unwrap();
                let bytes = writer.into_inner();
                let ReadGraph::Second(graph) = read(&bytes, ReadCapacity::default()).unwrap()
                else {
                    panic!("the writer emits generation 2");
                };
                let duplicate = second_length == 1;
                assert_eq!(graph.left_out, u64::from(duplicate));
                assert_eq!(graph.rdf.has_held_rows(), !duplicate);
                assert_eq!(
                    graph.frame_failures.iter().any(|finding| matches!(
                        finding.failure,
                        ReadFailure::Content(ContentError::Malformed(wire))
                            if wire.reason == MalformedReason::UnorderedOrRepeated
                    )),
                    duplicate
                );
            }
        }
    }

    #[test]
    fn parity_writer_covers_both_spans_of_a_crossing_chunk() {
        let mut bytes = Vec::with_capacity(8_389_487);
        bytes.extend((0_u8..=255).cycle().take(8_389_487));
        let digest = unit_digest(&bytes);
        let mut writer = SegmentWriter::new_with_parity(Vec::new()).unwrap();
        writer.append_chunk(&bytes, &digest).unwrap();

        // Use the P5 crossing input. The registry 3 opener changes the
        // chunk identifier and the parity covering that identifier.
        let expected = purrdf_hash::hex::decode_32(
            "26f80ad38ee6aea8b0fdc7d7cf70e0242367665e3425a2b1f28f3426416f6183",
        )
        .unwrap();
        let output = writer.into_inner();
        assert_eq!(purrdf_hash::blake3::hash(&output).as_bytes(), &expected);

        let ReadGraph::Second(graph) = read(&output, ReadCapacity::default()).unwrap() else {
            panic!("generation 2");
        };
        let mut frames = graph
            .frame_wire
            .iter()
            .filter(|frame| frame.frame_type == Some(FrameType::Parity as u64));
        let first = frames.next().unwrap();
        assert_eq!(frames.count(), 1);
        // The streaming writer emits full spans only. Exactly the remaining
        // bytes of the crossing chunk are outside their protection.
        let protected = 2 * crate::v2::parity::SPAN_BYTES;
        assert_eq!(
            graph.parity_findings,
            [crate::v2::ParityFinding {
                offset: protected,
                kind: crate::v2::ParityFindingKind::UnprotectedTail(first.offset - protected),
            }]
        );

        let mut partial = vec![0; 8_389_620];
        let mut writer = SegmentWriter::new_with_parity(partial.as_mut_slice()).unwrap();
        let error = writer.append_chunk(&bytes, &digest).unwrap_err();
        assert!(
            matches!(error, SegmentWriteError::Io(error) if error.kind() == std::io::ErrorKind::WriteZero)
        );
        assert_eq!(writer.head(), None);
        assert!(matches!(
            writer.add_commit(),
            Err(SegmentWriteError::IncompleteFrame)
        ));
    }
}

#[cfg(test)]
mod blob_parts_tests {
    use super::{FrameCompression, SegmentWriter};

    /// `add_blob_parts` writes the same frames and returns the same digest as
    /// `add_blob` over the concatenated bytes, for zero-length, one-part and
    /// many-part blobs, with and without compression and a media type, and
    /// with payload reuse, where the repeat of each blob is a reference.
    #[test]
    fn add_blob_parts_is_byte_identical_to_add_blob_over_the_concatenation() {
        use super::PayloadReuse;
        let compressible = vec![b'a'; 300];
        let many: Vec<Vec<u8>> = (0..200_u8).map(|index| vec![index; 7]).collect();
        let shapes: Vec<Vec<&[u8]>> = vec![
            vec![],
            vec![b""],
            vec![b"alpha"],
            vec![b"al", b"", b"pha"],
            vec![&compressible[..100], &compressible[100..]],
            many.iter().map(Vec::as_slice).collect(),
        ];
        for (compressed, reusing) in [(false, false), (true, false), (false, true), (true, true)] {
            for media in [None, Some("text/plain")] {
                for parts in &shapes {
                    let concatenated: Vec<u8> = parts.concat();
                    let open = || {
                        let writer = if reusing {
                            SegmentWriter::new_reusing(Vec::new(), PayloadReuse::new(8, 1 << 16))
                                .expect("a segment opens")
                        } else {
                            SegmentWriter::new(Vec::new()).expect("a segment opens")
                        };
                        if compressed {
                            writer.compressed(FrameCompression::level(3).expect("level 3"))
                        } else {
                            writer
                        }
                    };
                    let mut whole = open();
                    let mut streamed = open();
                    let mut whole_digest = None;
                    let mut streamed_digest = None;
                    for _ in 0..2 {
                        whole_digest = Some(
                            whole
                                .add_blob(&concatenated, media)
                                .expect("the blob appends"),
                        );
                        streamed_digest = Some(
                            streamed
                                .add_blob_parts(parts.iter().copied(), media)
                                .expect("the parts append"),
                        );
                    }
                    assert_eq!(
                        streamed_digest,
                        whole_digest,
                        "digest, {} parts",
                        parts.len()
                    );
                    assert!(!whole.sink.is_empty(), "the frames reach the sink");
                    assert_eq!(
                        streamed.sink,
                        whole.sink,
                        "frames, {} parts, compressed {compressed}, reusing {reusing}",
                        parts.len()
                    );
                    if reusing {
                        let reused = streamed.reuse_counters().expect("reuse is elected").reused;
                        assert_eq!(reused, u64::from(concatenated.len() >= 64));
                    }
                }
            }
        }
    }
}
