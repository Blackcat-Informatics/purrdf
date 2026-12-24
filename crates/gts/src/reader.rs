// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The GTS reader: parse a CBOR Sequence, verify the id/prev chain, fold the
//! log — mirror of `src/purrdf_tools/gts/reader.py`.
//!
//! Implements the Baseline Reader contract (§2.1): chain verification (§9.1),
//! the value-union fold (§7.5), opaque/damaged degradation (§7.6), torn-append
//! detection (§3), and the canonical diagnostics (§2.3). The default
//! [`read`] path carries no content keys: `sig` frames record as
//! `"unverified"` and `encrypt`-class frames degrade to `missing-key` opaque
//! nodes. Callers that hold content keys can use [`read_with_options`].

use std::borrow::Cow;
use std::collections::BTreeMap;

use crate::{FastMap, FastSet};
use std::io::Read;
use std::sync::Arc;

use crate::dictionary::{DictionaryError, DictionaryLimits, TermKey, TermLease, TermStorage};
use crate::term_table::{StoredTerms, TermsRef};

mod fold_error;
use fold_error::FoldError;

mod append_error;
pub use append_error::AppendError;

mod payload;
mod payload_error;
use payload_error::{PayloadCause, PayloadError};

mod read_limits;
pub use read_limits::{GtsReadLimitError, GtsReadLimits, GtsReadResource, GtsReadUsage};

mod reifier_index;
use reifier_index::ReifierIndex;

use purrdf_lex::cbor::{self, BorrowedItem, Value, ValueRef};
mod admission;
mod encoded_frame;
pub mod indexed;
mod replay;
pub(crate) mod term_decode;
use encoded_frame::{BlobBytes, Payload, StreamItem};
mod conversion;
pub use conversion::{
    ConversionCapacity, ConversionError, ConversionOutcome, ConversionProof, ConversionProofCheck,
    ConversionProofChecks, ConversionReason, ConversionStop, convert, convert_with_stop,
    verify_conversion_proof,
};

use crate::codec::{Codec, CodecError};
use crate::model::{
    AnnotationRow, BlobEntry, ByteRange, Diagnostic, Graph, OpaqueNode, Quad, ReifierRow,
    Signature, StreamableInfo, Suppression, Term,
};
use crate::reader_index::DigestIndex;
use crate::reader_layout::{IndexRecord, check_index_mmr, layout_check};
use crate::reader_rows::{
    RowCheckError, RowDecode, RowError, TermIdBase, check_quad_positions, decode_annotation_row,
    decode_reifier_row, numeric_row, take_storage_failure,
};
use crate::reader_union::union_segments;
use crate::stream::DIGEST as STREAM_DIGEST;
use crate::wire::{
    MAGIC, VERSION, content_id, digest_label, digest_str, header_id, map_get, unwrap_header,
};
use crate::wire::{TornAppendError, iter_items_with_error};

pub(crate) fn as_i128(v: &Value) -> Option<i128> {
    v.as_integer().map(i128::from)
}

/// Coerce a value to a non-negative index, else `None` (Python `_as_int`).
pub(crate) fn as_idx(v: &Value) -> Option<usize> {
    as_i128(v).and_then(|n| usize::try_from(n).ok())
}

pub(crate) fn text_or<'a>(v: Option<&'a Value>, default: &'a str) -> &'a str {
    v.and_then(Value::as_text).unwrap_or(default)
}

/// Borrow raw blob bytes and move decoded transform output without copying.
fn payload_bytes(value: Payload<'_>) -> Result<Option<Cow<'_, [u8]>>, PayloadError> {
    match value {
        Payload::Value(value) => value
            .map(ValueRef::bytes)
            .transpose()
            .map(Option::flatten)
            .map_err(|cause| PayloadError::Damaged(PayloadCause::Cbor(cause))),
        Payload::Blob(bytes) => Ok(Some(bytes)),
        Payload::Encoded(_) => unreachable!("blob decoding returns bytes, never an RDF item"),
    }
}

fn diag_code_for(reason: &str) -> &'static str {
    match reason {
        "missing-key" => "MissingKey",
        _ => "UnknownCodec",
    }
}

/// Resolve public blob metadata's digest using the reader's identity convention.
///
/// Accepts 64 lowercase hexadecimal digits with or without the `blake3:` prefix,
/// or a 32-byte digest value.
/// The original metadata is borrowed and unchanged. This only resolves the
/// declaration; callers authenticating payloads must compare the result with the
/// decoded content digest and reject ambiguous metadata keys separately.
#[must_use]
pub fn public_blob_digest(value: &Value) -> Option<String> {
    let Value::Map(entries) = value else {
        return None;
    };
    match map_get(entries, "digest") {
        Some(Value::Text(text)) => {
            let hex = text.strip_prefix("blake3:").unwrap_or(text);
            purrdf_hash::hex::decode_32_canonical(hex).map(|digest| digest_label(&digest))
        }
        Some(Value::Bytes(bytes)) if bytes.len() == 32 => Some(digest_label(bytes)),
        _ => None,
    }
}

/// Diagnostic code for a payload refused by a caller-supplied byte ceiling.
///
/// Distinct from `DamagedFrame` so a consumer can tell "I declined to spend the
/// bytes" from "the container is corrupt" without parsing the detail string.
/// Only a sink that supplies a blob byte limit can provoke it.
pub const BLOB_BUDGET_DIAGNOSTIC: &str = "BlobBudget";

/// Diagnostic code for caller scratch storage that failed during whole-read
/// admission.
///
/// The diagnostic carries the original storage failure as its native cause and
/// has no frame index. It is distinct from `DamagedFrame`: the container is not
/// at fault, and the read stopped before any other sink callback.
pub const SCRATCH_FAILURE_DIAGNOSTIC: &str = "ScratchStorageFailure";

/// Diagnostic code for a whole non-blob frame refused by a caller-supplied
/// byte ceiling.
///
/// Deliberately distinct from [`BLOB_BUDGET_DIAGNOSTIC`]: declining one blob
/// payload leaves the RDF dataset intact, whereas dropping a frame removes rows
/// the caller was relying on. A consumer that treats the first as recoverable
/// must not silently treat the second the same way.
pub const FRAME_BUDGET_DIAGNOSTIC: &str = "FrameBudget";

/// Identity for a payload a ceiling refused, and whether this reader proved it.
///
/// With no transform chain the wire bytes are the decoded bytes, so hashing them
/// is exact and costs no memory — that identity is *proved*. Otherwise the only
/// candidate is the container's own `pub.digest`, which cannot be checked
/// against a payload that was never decoded. The distinction matters downstream:
/// acting on an unverified claim lets a container assert a refused payload's
/// identity, and so decide how a selector resolves.
fn refused_identity(
    chain: &[Codec],
    d: Option<cbor::ByteChunks<'_>>,
    pub_meta: Option<&Value>,
) -> (Option<String>, bool) {
    if chain.is_empty()
        && let Some(raw) = d
    {
        return (Some(crate::wire::digest_chunks(raw)), true);
    }
    (pub_meta.and_then(public_blob_digest), false)
}

fn decrypt_codec(
    codec: &Codec,
    data: &[u8],
    content_key: &ContentKeyResolver<'_>,
    limit: usize,
) -> Result<Vec<u8>, CodecError> {
    if codec.name != "cose-encrypt0" {
        return Err(CodecError::Unavailable {
            reason: "missing-key",
            detail: crate::codec::CodecUnavailable::NoDecryptor(codec.name.clone()),
        });
    }
    crate::cose::decrypt0_bounded(data, content_key, limit).map_err(|err| match err {
        crate::cose::BoundedDecrypt0Error::Crypto(err) => CodecError::Unavailable {
            reason: "missing-key",
            detail: crate::codec::CodecUnavailable::Decrypt {
                codec: codec.name.clone(),
                cause: err,
            },
        },
        crate::cose::BoundedDecrypt0Error::Limit => CodecError::Limit { limit },
    })
}

/// Final state returned by [`read_to_sink`].
///
/// The streaming API emits rows as segment-local events and does not construct
/// the final union [`Graph`]. This result carries the observable file-level
/// state that callers still need for verification and freshness checks.
#[derive(Clone, Debug, Default)]
pub struct StreamingReadResult {
    /// Reader diagnostics in the same order as [`read`] would report them.
    pub diagnostics: Vec<Diagnostic>,
    /// Ordered per-segment head ids.
    pub segment_heads: Vec<Vec<u8>>,
    /// Ordered per-segment profile names.
    pub segment_profiles: Vec<String>,
    /// Ordered per-segment metadata snapshots.
    pub segment_meta: Vec<Vec<(String, Value)>>,
    /// Ordered per-segment streamable-layout state.
    pub segment_streamable: Vec<StreamableInfo>,
    /// Byte offset of a torn trailing CBOR item, if present.
    pub torn: Option<u64>,
}

/// Physical provenance of one streamed frame: where its bytes live and what it
/// hashes to.
///
/// Fired once per frame by [`read_to_sink_from_reader`] (and its callers)
/// before that frame's rows are folded, so index builders can record byte
/// offsets without re-parsing the source. The field semantics mirror
/// `replication::FrameInventory`, the offline equivalent computed from a
/// fully-buffered file.
#[derive(Clone, Debug)]
pub struct FrameContext<'a> {
    /// Zero-based segment index.
    pub segment_index: u64,
    /// Zero-based frame index within the segment (excludes the header).
    pub frame_index: u64,
    /// Frame content-id: the stored `"id"` when present and self-hash-valid,
    /// else the recomputed id; empty for a non-map placeholder frame.
    pub content_id: &'a [u8],
    /// `[start, end)` byte range of this frame in the source.
    pub range: ByteRange,
    /// Wire `"t"` value; `"<non-map>"` for a non-map placeholder frame.
    pub frame_type: &'a str,
    /// True when both the id self-hash and the `prev`-chain link hold.
    pub valid: bool,
}

impl FrameContext<'_> {
    /// Recompute the content-id over `source[range]` and compare it to
    /// [`Self::content_id`].
    ///
    /// Returns `false` when the range is out of bounds, the bytes fail to
    /// decode as CBOR, or the decoded value is not a map — a damaged frame
    /// never verifies.
    pub fn verify(&self, source: &[u8]) -> bool {
        let (Ok(start), Ok(end)) = (
            usize::try_from(self.range.start),
            usize::try_from(self.range.end),
        ) else {
            return false;
        };
        let Some(bytes) = source.get(start..end) else {
            return false;
        };
        let Ok((item, used)) = cbor::borrowed_prefix(bytes, cbor::Limits::DEFAULT) else {
            return false;
        };
        if used != bytes.len() {
            return false;
        }
        crate::wire::content_id_encoded(item).is_ok_and(|id| id == self.content_id)
    }
}

/// Borrowed payload and public metadata for one accepted inline blob occurrence.
///
/// This event carries no RDF term ids. Its segment index and the preceding
/// [`StreamingSink::frame`] event identify its exact physical source. A later
/// occurrence may replace a digest's public metadata; absent metadata preserves
/// earlier metadata under the ordinary cross-segment union contract.
#[non_exhaustive]
#[derive(Debug)]
pub struct BlobPayload<'a> {
    /// Zero-based segment containing this occurrence.
    pub segment_index: u64,
    /// Declared content digest, or the computed digest when not declared.
    pub digest: &'a str,
    /// The reader verified this identity from decoded bytes before this event.
    pub digest_computed: bool,
    /// Public metadata available at this occurrence, independent of RDF rows.
    pub metadata: Option<&'a Value>,
    /// True only when this occurrence explicitly declares public metadata.
    /// False distinguishes inherited segment metadata from a new declaration.
    pub metadata_declared: bool,
    /// Decoded bytes for an empty codec chain, otherwise transformed wire bytes.
    /// `BlobContent::Absent` exposes an occurrence without readable bytes.
    pub bytes: BlobContent<'a>,
    /// Whether the occurrence contains a payload field at all. A present field
    /// with `BlobContent::Absent` is malformed, distinct from a metadata-only update.
    pub payload_present: bool,
    /// Original blob byte-string length before any eager decoding. For a snapshot
    /// entry this is the embedded blob length, excluding its enclosing RDF frame.
    /// Metadata-only occurrences have length zero.
    pub encoded_len: usize,
    /// Resolved transform chain for `bytes`; apply in reverse to decode.
    pub codecs: &'a [Codec],
}

/// Inline bytes backed by admitted source chunks or seekable staging storage.
pub enum BlobContent<'a> {
    /// A metadata-only occurrence, with no payload bytes.
    Absent,
    /// Original definite or indefinite CBOR byte-string chunks.
    Chunks(cbor::ByteChunks<'a>),
    /// Decoded snapshot bytes replayed without retaining a complete buffer.
    Reader {
        /// Bounded reader positioned at the start of the payload.
        source: &'a mut dyn Read,
        /// Exact decoded payload length, verified by the reader.
        len: usize,
    },
}

purrdf_hash::debug_non_exhaustive!(['a] BlobContent<'a> {});

impl<'a> BlobContent<'a> {
    /// Whether no payload was supplied, distinct from an empty byte string.
    pub fn is_absent(&self) -> bool {
        matches!(self, Self::Absent)
    }
    /// Exact bytes in this source, before applying any declared codecs.
    pub fn len(&self) -> usize {
        match self {
            Self::Absent => 0,
            Self::Chunks(bytes) => bytes.byte_len(),
            Self::Reader { len, .. } => *len,
        }
    }
    /// Whether the supplied payload has no bytes.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Borrow source-backed chunks when this occurrence uses contiguous input.
    pub fn chunks(&self) -> Option<cbor::ByteChunks<'a>> {
        match self {
            Self::Chunks(bytes) => Some(*bytes),
            _ => None,
        }
    }
    /// Read either backing without concatenating it in memory.
    pub fn reader(&mut self) -> Option<&mut (dyn Read + '_)> {
        match self {
            Self::Absent => None,
            Self::Chunks(bytes) => Some(bytes),
            Self::Reader { source, .. } => Some(&mut **source),
        }
    }
}

/// Typed reason a reader could not provide one inline blob occurrence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlobRefusalKind {
    /// A caller-supplied payload byte ceiling.
    ByteBudget,
    /// A recognized codec/key capability is unavailable.
    UnavailableCapability,
}

/// Recover the original typed refusal from a native payload diagnostic.
/// Storage failures and diagnostics without their original cause return `None`.
#[must_use]
pub fn blob_refusal_kind(diagnostic: &Diagnostic) -> Option<BlobRefusalKind> {
    let crate::model::DiagnosticCause::Native(cause) = diagnostic.cause.as_ref()? else {
        return None;
    };
    let error: &(dyn std::error::Error + 'static) = &***cause;
    error.downcast_ref::<PayloadError>()?.blob_refusal_kind()
}

/// One inline blob occurrence refused by a byte ceiling or missing capability.
///
/// Reported so a selecting consumer still learns a candidate was present. It
/// carries everything decidable without spending the bytes: the container's
/// declared public metadata (so a representation selector can still match), the
/// physical source, and the encoded length that was rejected.
#[non_exhaustive]
#[derive(Clone, Copy, Debug)]
pub struct BlobRefusal<'a> {
    /// Original typed admission reason.
    pub kind: BlobRefusalKind,
    /// Zero-based segment containing this occurrence.
    pub segment_index: u64,
    /// Declared content digest, when the container published one.
    ///
    /// `None` for a payload with no public digest: refusing happens before the
    /// decode that would compute it, so no identity is available. Such a blob is
    /// matchable by representation and provenance, never by digest.
    pub digest: Option<&'a str>,
    /// Public metadata available at this occurrence, independent of RDF rows.
    pub metadata: Option<&'a Value>,
    /// Whether this reader computed [`Self::digest`] from the payload itself.
    ///
    /// False means the value is the container's unverified claim, which no
    /// consumer should treat as identity: the payload was refused before any
    /// decode, so nothing checked it.
    pub digest_computed: bool,
    /// Original blob byte-string length that was refused.
    pub encoded_len: usize,
    /// Which ceiling fired, in the reader's own words.
    pub detail: &'a str,
    /// Original reader refusal borrowed for the duration of the callback.
    pub cause: &'a dyn purrdf_hash::error::NativeError,
}

impl purrdf_hash::error::StructuredError for BlobRefusal<'_> {
    purrdf_hash::error_visit! {
        @record self{kind,segment_index,digest,metadata,digest_computed,encoded_len,detail,cause}=>"gts-blob-refusal"{
            "kind"=>Code(match self.kind {BlobRefusalKind::ByteBudget=>"byte-budget", BlobRefusalKind::UnavailableCapability=>"unavailable-capability"}),
            "segment_index"=>Unsigned(u128::from(self.segment_index)),
            "digest"=>Value(self.digest.map_or(purrdf_hash::error::ErrorValue::Absent,purrdf_hash::error::ErrorValue::Text)),
            "metadata"=>Value(self.metadata.map_or(purrdf_hash::error::ErrorValue::Absent, |value|purrdf_hash::error::ErrorValue::Record(value))),
            "digest_computed"=>Boolean(self.digest_computed),
            "encoded_len"=>ByteCount(self.encoded_len as u128),
            "detail"=>Text(self.detail),"cause"=>Cause(self.cause),
        }
    }
}

/// Sink for [`read_to_sink`] events.
///
/// Term ids in events are segment-local ids. A sink that needs a file-level
/// union should intern by value using the same rules as [`read`]; sinks that
/// project rows into a table can usually consume the segment-local ids directly
/// with the segment index as the scope.
pub trait StreamingSink {
    /// Whether the reader should deliver another event.
    ///
    /// A false result stops before the active segment is finalized. This is the
    /// cancellation seam used by whole-read admission: a refused drive cannot
    /// publish a partial dataset through end-of-segment callbacks.
    fn continue_reading(&self) -> bool {
        true
    }
    /// One complete CBOR sequence item, before it is processed.
    fn item(&mut self, _encoded_bytes: usize) {}
    /// Encoded item parsing stopped before allocation at the first excess byte.
    fn encoded_frame_refused(&mut self, _required: usize, _limit: usize) {}
    /// Streaming input crossed its complete encoded-byte ceiling.
    fn encoded_input_refused(&mut self, _required: usize, _limit: usize) {}
    /// One payload's exact decoded extent after bounded decoding succeeds.
    fn decoded_payload(&mut self, _blob: bool, _bytes: usize) {}
    /// A bounded decoder stopped at the first byte beyond its effective limit.
    fn decoded_payload_refused(&mut self, _blob: bool, _required: usize, _limit: usize) {}
    /// Report a decoded refusal whose transform work was already admitted.
    fn decoded_payload_refused_accounted(&mut self, blob: bool, required: usize, limit: usize) {
        self.decoded_payload_refused(blob, required, limit);
    }
    /// Current aggregate retained reader metadata entries.
    fn retained_metadata(&mut self, _entries: usize) {}
    /// Admit new retained metadata entries before they are stored.
    fn metadata_entries(&mut self, _additional: usize) {}
    /// Admit measurable allocation/copy work before retaining derived bytes.
    fn work(&mut self, _units: usize) {}
    /// Admit bytes produced by one real transform stage.
    fn transform_work(&mut self, units: usize) {
        self.work(units);
    }
    /// Report a decoded payload whose transform-stage work was already admitted.
    fn decoded_payload_accounted(&mut self, blob: bool, bytes: usize) {
        self.decoded_payload(blob, bytes);
    }
    /// Remaining transform work a decoder may perform before its next callback.
    fn transform_work_limit(&self) -> Option<usize> {
        None
    }
    /// Optional complete encoded-input bound for streaming readers.
    fn encoded_input_limit(&self) -> Option<usize> {
        None
    }
    /// Optional encoded bound for each header or frame.
    fn encoded_frame_limit(&self) -> Option<usize> {
        None
    }
    /// Supply provisional replay storage for bounded transformed-frame decoding.
    /// The reader calls this once per transformed non-blob frame in each pass,
    /// and the whole-read limit entry points make an admission pass before the
    /// fold. A supplied failure, at open or while the frame is spooled, is
    /// reported with its native cause and never selects resident fallback
    /// storage; the admission pass stops on it before the real drive runs.
    fn frame_scratch(&mut self) -> Option<std::io::Result<Box<dyn cbor::ReplayStorage>>> {
        None
    }
    /// Per-frame provenance, fired once per frame before its rows are processed.
    fn frame(&mut self, _ctx: FrameContext<'_>) {}
    /// Accepted term row, shared with the reader's segment validation table.
    /// The reader releases its owner after segment validation; a sink may keep
    /// this handle without copying the term's strings.
    fn term(&mut self, _segment_index: u64, _term_id: usize, _term: Arc<Term>) {}
    /// Accept a term while retaining its original admission owner through use.
    /// Stored readers call this method instead of the legacy `Arc` callback.
    ///
    /// # Errors
    /// Refuses a sink that has not selected the admitted ownership protocol.
    fn stored_term(
        &mut self,
        _segment_index: u64,
        _term_id: usize,
        _term: TermLease,
    ) -> Result<(), DictionaryError> {
        Err(DictionaryError::UnsupportedSink)
    }
    /// Accepted quad row.
    fn quad(&mut self, _segment_index: u64, _quad: Quad) {}
    /// Accepted reifier row.
    fn reifier(&mut self, _segment_index: u64, _reifier: ReifierRow) {}
    /// Accepted annotation row.
    fn annotation(&mut self, _segment_index: u64, _annotation: AnnotationRow) {}
    /// Accepted suppression directive.
    fn suppression(&mut self, _segment_index: u64, _suppression: &Suppression) {}
    /// Accepted inline blob digest and declared metadata.
    fn blob(&mut self, _segment_index: u64, _digest: &str, _meta: Option<&Value>) {}
    /// Borrowed blob bytes with their public metadata and codec chain.
    ///
    /// The default is inert: existing sinks neither copy nor decode payloads.
    /// Called after the legacy metadata-only [`Self::blob`] event. The metadata
    /// is repeated here so consumers need not pair callbacks by arrival order.
    fn blob_payload(&mut self, _payload: BlobPayload<'_>) {}
    /// A blob this sink's own byte ceiling refused, before it was decoded.
    ///
    /// Fires instead of [`Self::blob_payload`], and only for a sink that set a
    /// ceiling. A refused payload is reported rather than dropped so a selecting
    /// consumer can still see that a candidate existed: silently omitting it
    /// would let a ceiling change which blob a selector resolves to, turning a
    /// retention bound into a selection rule. The digest is absent whenever the
    /// container did not declare one, because refusing precedes hashing.
    fn blob_refused(&mut self, _refusal: BlobRefusal<'_>) {}
    /// Optional encoded-byte bound before eager blob decoding, including decryption.
    ///
    /// Existing sinks leave the reader behavior unchanged. This does not bound
    /// ordinary RDF frame decoding or reader frame buffers.
    fn blob_encoded_limit(&self) -> Option<usize> {
        None
    }
    /// Optional bound for each intermediate and final eager blob decode output.
    ///
    /// Existing sinks leave the reader behavior unchanged. Bounded collectors
    /// apply their per-blob limit before decoding without a public digest or
    /// decrypting with a content key. This does not bound ordinary RDF frame
    /// decoding, encoded COSE parsing buffers, or codec dictionary storage.
    fn blob_decode_limit(&self) -> Option<usize> {
        None
    }
    /// Whether declared-digest blobs must be decoded during this read.
    ///
    /// Whole-read admission enables this when a deferred decode could otherwise
    /// escape its decoded-byte or work ceiling. Ordinary sinks retain the GTS
    /// lazy-payload contract.
    fn eagerly_validate_declared_blobs(&self) -> bool {
        false
    }
    /// Decoded bound for a blob already contained in an admitted snapshot.
    ///
    /// Aggregate decoded bytes already include the enclosing snapshot, so this
    /// bound applies only the per-blob ceiling and any inner sink constraint.
    fn embedded_blob_limit(&self) -> Option<usize> {
        self.blob_decode_limit()
    }
    /// One embedded blob already included in the enclosing snapshot charge.
    fn embedded_blob(&mut self, _bytes: usize) {}
    /// An embedded blob exceeded its per-blob ceiling.
    fn embedded_blob_refused(&mut self, _required: usize, _limit: usize) {}
    /// Optional bound for decoding an ordinary (non-blob) frame's payload.
    ///
    /// A `snapshot` frame carries embedded blob bytes *inside* an RDF frame, so
    /// a blob ceiling alone leaves the real bomb unbounded: the memory is spent
    /// decoding the enclosing frame, long before any embedded entry is seen.
    /// Sinks that set no bound keep the previous unbounded behavior.
    fn frame_decode_limit(&self) -> Option<usize> {
        None
    }
    /// Opaque frame produced by unknown, encrypted, or damaged payloads.
    fn opaque(&mut self, _segment_index: u64, _opaque: &OpaqueNode) {}
    /// Signature status observed on a frame.
    fn signature(&mut self, _segment_index: u64, _signature: &Signature) {}
    /// Reader diagnostic.
    fn diagnostic(&mut self, _diagnostic: &Diagnostic) {}
    /// Completed segment head.
    fn segment_head(&mut self, _segment_index: u64, _head: &[u8]) {}
    /// Completed segment streamable-layout state.
    fn streamable_layout(&mut self, _segment_index: u64, _info: &StreamableInfo) {}
}

/// Resolves a 32-byte content key by COSE recipient `kid`.
pub type ContentKeyResolver<'a> = dyn Fn(&str) -> Option<[u8; 32]> + 'a;

/// Reader options for keyed/full-reader paths.
#[derive(Clone, Copy, Default)]
pub struct ReadOptions<'a> {
    /// Permit multi-segment `cat` composition.
    pub allow_segments: bool,
    /// Expected last segment head for freshness/truncation checks.
    pub expected_head: Option<&'a [u8]>,
    /// Optional content-key provider for `COSE_Encrypt0` payloads.
    pub content_key: Option<&'a ContentKeyResolver<'a>>,
}

impl std::fmt::Debug for ReadOptions<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadOptions")
            .field("allow_segments", &self.allow_segments)
            .field("expected_head", &self.expected_head)
            .field("content_key", &self.content_key.map(|_| "<resolver>"))
            .finish()
    }
}

impl<'a> ReadOptions<'a> {
    /// Build options matching the legacy [`read`] signature.
    pub fn new(allow_segments: bool, expected_head: Option<&'a [u8]>) -> Self {
        Self {
            allow_segments,
            expected_head,
            content_key: None,
        }
    }

    /// Add a content-key provider for decrypting `COSE_Encrypt0` frames.
    #[must_use]
    pub fn with_content_key(mut self, resolver: &'a ContentKeyResolver<'a>) -> Self {
        self.content_key = Some(resolver);
        self
    }
}

pub(crate) fn push_diagnostic(
    g: &mut Graph,
    sink: &mut Option<&mut dyn StreamingSink>,
    diagnostic: Diagnostic,
) {
    if let Some(sink) = sink.as_deref_mut() {
        sink.diagnostic(&diagnostic);
        if !sink.continue_reading() {
            return;
        }
    }
    g.diagnostics.push(diagnostic);
}

fn push_result_diagnostic(
    result: &mut StreamingReadResult,
    sink: &mut dyn StreamingSink,
    diagnostic: Diagnostic,
) {
    sink.diagnostic(&diagnostic);
    result.diagnostics.push(diagnostic);
}

fn absorb_segment_result(result: &mut StreamingReadResult, segment: &mut Graph) {
    result.diagnostics.append(&mut segment.diagnostics);
    result.segment_heads.append(&mut segment.segment_heads);
    result
        .segment_profiles
        .append(&mut segment.segment_profiles);
    result.segment_meta.append(&mut segment.segment_meta);
    result
        .segment_streamable
        .append(&mut segment.segment_streamable);
}

/// Mutable fold state; one per segment (and shared by the snapshot handler).
struct Folder<'g, 's, 'k> {
    g: &'g mut Graph,
    // Present only for streaming folds; materialized folds write Graph::terms.
    shared_terms: Option<&'g mut Vec<Arc<Term>>>,
    stored_terms: Option<&'g dyn StoredTerms>,
    dictionary_failure: Option<DictionaryError>,
    sink: Option<&'s mut dyn StreamingSink>,
    content_key: Option<&'k ContentKeyResolver<'k>>,
    segment_index: u64,
    materialize: bool,
    // Only streamable segments can use these facts to qualify packaging.
    // Observe every quad in those segments, including facts that poison a shape.
    streamable: bool,
    provenance: crate::compact::ProvenanceSubjects,
    catalog: FastMap<i128, Codec>,
    blob_index: DigestIndex,
    blob_meta_index: DigestIndex,
    // Layout-state bookkeeping (§3.3): intact index frames seen, digests the
    // graph has described via stream:digest so far, and each inline blob's
    // arrival (frame index, digest, was-it-described-at-arrival).
    index_records: Vec<IndexRecord>,
    described: FastSet<String>,
    blob_events: Vec<(u64, String, bool)>,
    // Reifier ids seen bound to more than one triple, with the frame index of
    // the rebinding row. Legitimate on its own (§7.1 `tt`); only ambiguous for a
    // legacy `rf`-only quoted-triple term, which is checked once the segment is
    // fully folded (see `report_ambiguous_reifiers`).
    rebound_reifiers: Vec<(usize, u64)>,
    // Anchors and first bindings by reifier id, plus distinct rows only when
    // materializing `g.reifiers`, so a `reifies` row never scans either table.
    reifier_index: ReifierIndex,
}

struct TransformAdmission<'a, 's> {
    sink: &'a mut Option<&'s mut dyn StreamingSink>,
    stored_limit: Option<usize>,
    blob: bool,
    transformed: bool,
}

impl payload::TransformAdmission for TransformAdmission<'_, '_> {
    fn limit(&self) -> Option<usize> {
        let sink_limit = self.sink.as_deref().and_then(|sink| {
            if self.blob {
                sink.blob_decode_limit()
            } else {
                sink.frame_decode_limit()
            }
        });
        match (sink_limit, self.stored_limit) {
            (Some(limit), Some(stored)) => Some(limit.min(stored)),
            (None, Some(stored)) => Some(stored),
            (limit, None) => limit,
        }
    }

    fn produced(&mut self, bytes: usize) -> bool {
        self.transformed = true;
        let Some(sink) = self.sink.as_deref_mut() else {
            return true;
        };
        sink.transform_work(bytes);
        sink.continue_reading()
    }
}

impl Folder<'_, '_, '_> {
    fn sink_accepting(&self) -> bool {
        self.sink
            .as_deref()
            .is_none_or(StreamingSink::continue_reading)
    }

    fn report_decoded_refusal(&mut self, blob: bool, error: &PayloadError) {
        if let Some((required, limit)) = error.decoded_limit_refusal()
            && let Some(sink) = self.sink.as_deref_mut()
        {
            sink.decoded_payload_refused(blob, required, limit);
        }
    }

    fn report_accounted_decoded_refusal(&mut self, blob: bool, error: &PayloadError) {
        if let Some((required, limit)) = error.decoded_limit_refusal()
            && let Some(sink) = self.sink.as_deref_mut()
        {
            sink.decoded_payload_refused_accounted(blob, required, limit);
        }
    }

    fn account_transform_work(&mut self, units: usize) -> Result<bool, PayloadError> {
        if units == 0 {
            return Ok(false);
        }
        if let Some(sink) = self.sink.as_deref_mut() {
            sink.transform_work(units);
            if !sink.continue_reading() {
                return Err(PayloadError::Cancelled);
            }
        }
        Ok(true)
    }

    fn decode_limit(&self, blob: bool) -> Option<usize> {
        let sink_limit = self.sink.as_deref().and_then(|sink| {
            if blob {
                sink.blob_decode_limit()
            } else {
                sink.frame_decode_limit()
            }
        });
        match (sink_limit, self.stored_terms) {
            (Some(limit), Some(terms)) => Some(limit.min(terms.limits().decoded_frame_bytes)),
            (None, Some(terms)) => Some(terms.limits().decoded_frame_bytes),
            (limit, None) => limit,
        }
    }

    fn terms(&self) -> TermsRef<'_> {
        TermsRef::from_sources(
            self.stored_terms,
            self.shared_terms.as_deref().map(Vec::as_slice),
            &self.g.terms,
        )
    }

    fn row_terms(&mut self) -> (TermsRef<'_>, &mut Option<DictionaryError>) {
        (
            TermsRef::from_sources(
                self.stored_terms,
                self.shared_terms.as_deref().map(Vec::as_slice),
                &self.g.terms,
            ),
            &mut self.dictionary_failure,
        )
    }

    /// Report the ONE shape a multi-bound reifier id can still break: a
    /// quoted-triple term that carries no `tt` of its own and resolves its
    /// components through that id, so the file asks for a single term with two
    /// different meanings. The bindings themselves are kept (nothing is
    /// dropped); the term resolves through the FIRST binding, and the
    /// diagnostic makes the ambiguity loud rather than silent.
    ///
    /// Run after the whole segment is folded so it does not depend on whether
    /// the `terms` frame happened to precede the `reifies` frame.
    fn report_ambiguous_reifiers(&mut self) -> Result<(), DictionaryError> {
        for (rid, index) in std::mem::take(&mut self.rebound_reifiers) {
            let mut ambiguous = false;
            for &tid in self.reifier_index.anchors(rid) {
                let term = self.terms().required(tid)?;
                if term.triple.is_none() && term.reifier == Some(rid) {
                    ambiguous = true;
                    break;
                }
            }
            if ambiguous {
                self.diag(FoldError::ConflictingReifier { reifier: rid }, index);
                if !self.sink_accepting() {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    fn with_sink(&mut self, f: impl FnOnce(u64, &mut dyn StreamingSink)) {
        if let Some(sink) = self.sink.as_deref_mut() {
            f(self.segment_index, sink);
        }
    }

    fn diag(&mut self, error: FoldError, index: u64) {
        let detail = error.to_string();
        self.diag_native(error.diagnostic_code(), error, detail, index);
    }

    fn diag_native(
        &mut self,
        code: &'static str,
        error: impl purrdf_hash::error::NativeError + 'static,
        detail: String,
        index: u64,
    ) {
        let diagnostic = Diagnostic {
            code: code.into(),
            detail,
            frame_index: Some(index),
            cause: None,
        }
        .with_native_cause(error);
        push_diagnostic(self.g, &mut self.sink, diagnostic);
    }

    /// Report a payload the sink's own ceiling refused, before any decode.
    fn emit_blob_refusal(
        &mut self,
        (kind, cause): (BlobRefusalKind, &PayloadError),
        digest: Option<&str>,
        digest_computed: bool,
        declared_metadata: Option<&Value>,
        encoded_len: usize,
        detail: &str,
    ) {
        let segment_index = self.segment_index;
        let Some(sink) = self.sink.as_deref_mut() else {
            return;
        };
        sink.blob_refused(BlobRefusal {
            kind,
            cause,
            segment_index,
            digest,
            digest_computed,
            metadata: declared_metadata,
            encoded_len,
            detail,
        });
    }

    fn emit_blob(
        &mut self,
        digest: &str,
        digest_computed: bool,
        bytes: Option<cbor::ByteChunks<'_>>,
        codecs: &[Codec],
        declared_metadata: Option<&Value>,
        encoded_len: usize,
    ) {
        // Only a sink can observe the meta, so look it up only when one is
        // present — and borrow it (`self.g` shared, `self.sink` mut are
        // disjoint fields) instead of deep-cloning the CBOR map per blob.
        let Some(sink) = self.sink.as_deref_mut() else {
            return;
        };
        let meta = self.blob_meta_index.get(&self.g.blob_meta, digest);
        sink.blob(self.segment_index, digest, meta);
        if !sink.continue_reading() {
            return;
        }
        sink.blob_payload(BlobPayload {
            segment_index: self.segment_index,
            digest,
            digest_computed,
            metadata: declared_metadata.or(meta),
            metadata_declared: declared_metadata.is_some(),
            payload_present: bytes.is_some(),
            bytes: bytes.map_or(BlobContent::Absent, BlobContent::Chunks),
            encoded_len,
            codecs,
        });
    }

    fn push_opaque(&mut self, opaque: OpaqueNode) {
        self.with_sink(|segment_index, sink| sink.opaque(segment_index, &opaque));
        if !self.sink_accepting() {
            return;
        }
        if self.materialize {
            self.g.opaque.push(opaque);
        }
    }

    fn push_signature(&mut self, signature: Signature) {
        self.with_sink(|segment_index, sink| sink.signature(segment_index, &signature));
        if !self.sink_accepting() {
            return;
        }
        if self.materialize {
            self.g.signatures.push(signature);
        }
    }

    /// Resolve a frame's logical payload through its original shared codec path.
    fn payload<'frame>(
        &mut self,
        frame: &'frame [(Value, Value)],
        blob: bool,
        data: Option<ValueRef<'frame>>,
    ) -> Result<Payload<'frame>, PayloadError> {
        let encoded_blob_limit = self
            .sink
            .as_deref()
            .and_then(StreamingSink::blob_encoded_limit);
        let stored_limit = self
            .stored_terms
            .map(|terms| terms.limits().decoded_frame_bytes);
        let (decoded, transformed) = {
            let mut admission = TransformAdmission {
                sink: &mut self.sink,
                stored_limit,
                blob,
                transformed: false,
            };
            let decoded = (payload::PayloadContext {
                catalog: &self.catalog,
                content_key: self.content_key,
            })
            .decode(frame, blob, data, &mut admission, || encoded_blob_limit);
            (decoded, admission.transformed)
        };
        let payload = match decoded {
            Ok(payload) => payload,
            Err(error) => {
                if error.is_cancelled() {
                    return Err(error);
                }
                if let Some(actual) = error.decoded_extent()
                    && let Some(sink) = self.sink.as_deref_mut()
                {
                    if transformed {
                        sink.decoded_payload_accounted(blob, actual);
                    } else {
                        sink.decoded_payload(blob, actual);
                    }
                }
                if !self.sink_accepting() {
                    return Err(PayloadError::Cancelled);
                }
                self.report_decoded_refusal(blob, &error);
                if !self.sink_accepting() {
                    return Err(PayloadError::Cancelled);
                }
                return Err(error);
            }
        };
        if let Some(sink) = self.sink.as_deref_mut() {
            if transformed {
                sink.decoded_payload_accounted(blob, payload.decoded_len());
            } else {
                sink.decoded_payload(blob, payload.decoded_len());
            }
        }
        if !self.sink_accepting() {
            return Err(PayloadError::Cancelled);
        }
        Ok(payload)
    }

    /// Fold one already-verified frame into the graph.
    ///
    /// Total: a missing capability degrades to an opaque node, and a corrupt
    /// payload degrades to a `damaged` opaque node — the reader never aborts.
    fn fold_frame(&mut self, frame: &[(Value, Value)], index: u64, data: Option<ValueRef<'_>>) {
        // Borrowed from `frame` (a parameter, not `self`), so the `&mut self`
        // handler calls below are unaffected and no per-frame `String` is made.
        let ftype = text_or(map_get(frame, "t"), "");
        if let Some(Value::Array(ids)) = map_get(frame, "x") {
            let work = codec_copy_work(&self.catalog, ids);
            if let Some(sink) = self.sink.as_deref_mut() {
                sink.work(work);
            }
            if !self.sink_accepting() {
                return;
            }
        }
        if ftype == "blob" {
            self.h_blob_frame(frame, index, data);
            return;
        }
        if self.content_key.is_none()
            && let Some(Value::Array(ids)) = map_get(frame, "x")
            && !ids.is_empty()
            && let Some(scratch) = self
                .sink
                .as_deref_mut()
                .and_then(StreamingSink::frame_scratch)
        {
            if let Err(error) = self.spool_frame(frame, ftype, index, data, ids, scratch) {
                self.failed_payload(frame, ftype, index, error);
            }
            return;
        }
        let payload = match self.payload(frame, false, data) {
            Err(error) => {
                self.failed_payload(frame, ftype, index, error);
                return;
            }
            Ok(payload) => {
                if !self.sink_accepting() {
                    return;
                }
                payload
            }
        };
        let folded = (|| -> Result<(), PayloadError> {
            match ftype {
                "terms" => self.h_terms(payload.view(), index, TermIdBase(0))?,
                "quads" => self.h_quads(payload.view(), index, TermIdBase(0))?,
                "reifies" => self.h_reifies(payload.view(), index, TermIdBase(0))?,
                "annot" => self.h_annot(payload.view(), index, TermIdBase(0))?,
                "meta" => self.h_meta(payload.view().to_value()?.as_ref()),
                "suppress" => self.h_suppress(payload.view().to_value()?.as_ref()),
                "snapshot" => self.h_snapshot(payload.view(), index)?,
                "index" => self.h_index(payload.view().to_value()?.as_ref(), index),
                "opaque" => self.h_opaque(payload.view().to_value()?.as_ref()),
                _ => {
                    self.opaque(frame, ftype, "unknown-frame-type");
                    if !self.sink_accepting() {
                        return Ok(());
                    }
                    self.diag(
                        FoldError::UnknownFrameType {
                            frame_type: ftype.to_string(),
                        },
                        index,
                    );
                }
            }
            Ok(())
        })();
        if let Err(cause) = folded {
            self.failed_payload(frame, ftype, index, cause);
        }
    }

    fn failed_payload(
        &mut self,
        frame: &[(Value, Value)],
        frame_type: &str,
        index: u64,
        error: PayloadError,
    ) {
        if error.is_cancelled() || !self.sink_accepting() {
            return;
        }
        if let PayloadError::Dictionary(error) = error {
            self.dictionary_failure = Some(error);
            return;
        }
        if self.stored_terms.is_some() {
            let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(&error);
            while let Some(found) = cause {
                if let Some(original) = found.downcast_ref::<DictionaryError>() {
                    self.dictionary_failure = Some(original.clone());
                    return;
                }
                cause = found.source();
            }
        }
        self.opaque(frame, frame_type, error.opaque_reason());
        if !self.sink_accepting() {
            return;
        }
        let detail = error.diagnostic_detail();
        self.diag_native(
            error.diagnostic_code(FRAME_BUDGET_DIAGNOSTIC),
            error,
            detail,
            index,
        );
    }

    // -- per-type handlers ---------------------------------------------------

    fn damaged_row(&mut self, error: RowError, index: u64) {
        let message = error.to_string();
        self.diag_native("DamagedFrame", error, message, index);
    }

    fn h_terms(
        &mut self,
        payload: ValueRef<'_>,
        index: u64,
        base: TermIdBase,
    ) -> Result<(), PayloadError> {
        let Some(rows) = payload.array()? else {
            return Ok(());
        };
        for raw in rows {
            let raw = raw?.to_value()?;
            self.h_term_row(raw.as_ref(), index, base)?;
            if !self.sink_accepting() {
                break;
            }
        }
        Ok(())
    }

    fn h_term_row(
        &mut self,
        raw: &Value,
        index: u64,
        base: TermIdBase,
    ) -> Result<(), PayloadError> {
        let term_id = self.terms().len();
        let Some(term) = term_decode::decode(raw, term_id, base, |diagnostic| {
            if self.sink_accepting() {
                push_diagnostic(self.g, &mut self.sink, diagnostic.into_diagnostic(index));
            }
        }) else {
            return Ok(());
        };
        if !self.sink_accepting() {
            return Ok(());
        }
        if let Some(terms) = self.stored_terms {
            let lease = terms.append(&term)?;
            self.reifier_index.observe_term(term_id, &lease);
            if let Some(sink) = self.sink.as_deref_mut() {
                sink.stored_term(self.segment_index, term_id, lease)?;
            }
        } else if let Some(terms) = self.shared_terms.as_deref_mut() {
            let term = Arc::new(term);
            let accepted = if let Some(sink) = self.sink.as_deref_mut() {
                sink.term(self.segment_index, term_id, Arc::clone(&term));
                sink.continue_reading()
            } else {
                true
            };
            if !accepted {
                return Ok(());
            }
            terms.push(Arc::clone(&term));
            self.reifier_index.observe_term(term_id, &term);
        } else {
            self.g.terms.push(term);
            self.reifier_index
                .observe_term(term_id, &self.g.terms[term_id]);
        }
        Ok(())
    }

    fn h_quads(
        &mut self,
        payload: ValueRef<'_>,
        index: u64,
        base: TermIdBase,
    ) -> Result<(), PayloadError> {
        let Some(rows) = payload.array()? else {
            return Ok(());
        };
        for row in rows {
            self.h_quad_row(row?, index, base)?;
            if !self.sink_accepting() {
                break;
            }
        }
        Ok(())
    }

    fn h_quad_row(
        &mut self,
        row: ValueRef<'_>,
        index: u64,
        base: TermIdBase,
    ) -> Result<(), PayloadError> {
        let Some(items) = numeric_row::<4>(row)? else {
            return Ok(());
        };
        if items.width < 3 {
            return Ok(());
        }
        let raw = match base.row::<4>(items.values) {
            Ok(raw) => raw,
            Err(error) => {
                self.damaged_row(error, index);
                return Ok(());
            }
        };
        let [s, p, o, gslot] = raw.map(|value| value.and_then(|id| usize::try_from(id).ok()));
        let has_graph = items.width >= 4;
        if s.is_none() || p.is_none() || o.is_none() || (has_graph && gslot.is_none()) {
            let error = RowError::QuadIds {
                values: raw[..items.width.min(4)].to_vec(),
                width: items.width,
            };
            self.damaged_row(error, index);
            return Ok(());
        }
        let (Some(s), Some(p), Some(o)) = (s, p, o) else {
            return Ok(());
        };
        let (terms, failure) = self.row_terms();
        if let Err(detail) = check_quad_positions(terms, s, p, o, gslot, failure) {
            let detail = match detail {
                RowCheckError::Storage => return Err(take_storage_failure(failure).into()),
                RowCheckError::Position(detail) => detail,
            };
            let message = detail.to_string();
            self.diag_native("PositionConstraint", *detail, message, index);
            return Ok(());
        }
        let quad = (s, p, o, gslot);
        if self.streamable {
            let terms = TermsRef::from_sources(
                self.stored_terms,
                self.shared_terms.as_deref().map(Vec::as_slice),
                &self.g.terms,
            );
            self.provenance.observe_terms(terms, s, p, o)?;
        }
        self.with_sink(|segment_index, sink| sink.quad(segment_index, quad));
        if !self.sink_accepting() {
            return Ok(());
        }
        if self.materialize {
            self.g.quads.push(quad);
        }
        // Layout bookkeeping (§3.3): a stream:digest quad describes an
        // upcoming manifestation — record the IOU for the blob check.
        if self.terms().required(p)?.value.as_deref() == Some(STREAM_DIGEST)
            && let Some(obj) = self.terms().required(o)?.value.clone()
        {
            self.described.insert(obj);
        }
        Ok(())
    }

    fn h_reifies(
        &mut self,
        payload: ValueRef<'_>,
        index: u64,
        base: TermIdBase,
    ) -> Result<(), PayloadError> {
        let Some(rows) = payload.array()? else {
            self.diag(FoldError::ReifiesArray { snapshot: false }, index);
            return Ok(());
        };
        for row in rows {
            self.h_reifier_row(row?, index, base)?;
            if !self.sink_accepting() {
                break;
            }
        }
        Ok(())
    }

    fn h_reifier_row(
        &mut self,
        row: ValueRef<'_>,
        index: u64,
        base: TermIdBase,
    ) -> Result<(), PayloadError> {
        let row = numeric_row::<5>(row)?;
        let (terms, failure) = self.row_terms();
        let (rid, triple, gslot) = match decode_reifier_row(row, terms, base, failure) {
            RowDecode::Skip => return Ok(()),
            RowDecode::Storage => return Err(take_storage_failure(failure).into()),
            RowDecode::Row(row) => row,
            RowDecode::Damaged(detail) => {
                self.damaged_row(*detail, index);
                return Ok(());
            }
            RowDecode::Position(detail) => {
                let message = detail.to_string();
                self.diag_native("PositionConstraint", *detail, message, index);
                return Ok(());
            }
        };
        // `rdf:reifies` is NOT functional: one reifier id legitimately
        // binds several distinct triple terms (`r rdf:reifies <<s p o1>>`
        // and `r rdf:reifies <<s p o2>>` are both assertable, in the same
        // graph or in different ones). Every binding is therefore recorded;
        // the only thing a rebind can still break is the LEGACY indirect
        // spelling of a quoted-triple term (one that names this reifier id
        // through `rf` and carries no `tt` of its own), whose meaning would
        // become double-valued. That shape is flagged after the fold, once
        // every term and every binding of the segment has been seen.
        if let Some(terms) = self.stored_terms {
            terms.bind_first(rid, triple)?;
        }
        self.with_sink(|segment_index, sink| sink.reifier(segment_index, (rid, triple, gslot)));
        if !self.sink_accepting() {
            return Ok(());
        }
        if matches!(self.reifier_index.first_binding(rid), Some(existing) if existing != triple) {
            self.rebound_reifiers.push((rid, index));
        }
        self.reifier_index
            .record(self.g, (rid, triple, gslot), self.materialize);
        Ok(())
    }

    fn h_annot(
        &mut self,
        payload: ValueRef<'_>,
        index: u64,
        base: TermIdBase,
    ) -> Result<(), PayloadError> {
        let Some(rows) = payload.array()? else {
            return Ok(());
        };
        for row in rows {
            self.h_annotation_row(row?, index, base)?;
            if !self.sink_accepting() {
                break;
            }
        }
        Ok(())
    }

    fn h_annotation_row(
        &mut self,
        row: ValueRef<'_>,
        index: u64,
        base: TermIdBase,
    ) -> Result<(), PayloadError> {
        let row = numeric_row::<4>(row)?;
        let (terms, failure) = self.row_terms();
        let annotation = match decode_annotation_row(row, terms, base, failure) {
            RowDecode::Skip => return Ok(()),
            RowDecode::Storage => return Err(take_storage_failure(failure).into()),
            RowDecode::Row(row) => row,
            RowDecode::Damaged(detail) => {
                self.damaged_row(*detail, index);
                return Ok(());
            }
            RowDecode::Position(detail) => {
                let message = detail.to_string();
                self.diag_native("PositionConstraint", *detail, message, index);
                return Ok(());
            }
        };
        self.with_sink(|segment_index, sink| sink.annotation(segment_index, annotation));
        if !self.sink_accepting() {
            return Ok(());
        }
        if self.materialize {
            self.g.annotations.push(annotation);
        }
        Ok(())
    }

    fn h_blob_frame(&mut self, frame: &[(Value, Value)], index: u64, data: Option<ValueRef<'_>>) {
        let d = data.and_then(ValueRef::byte_chunks);
        let declared_metadata = map_get(frame, "pub");
        let declared_digest = declared_metadata.and_then(public_blob_digest);
        let malformed = if data.is_some() && d.is_none() {
            Some(PayloadCause::BlobNotBytes)
        } else if matches!(map_get(frame, "x"), Some(Value::Array(ids)) if !ids.is_empty())
            && d.is_none()
        {
            Some(PayloadCause::TransformedNotBytes)
        } else if d.is_none() && declared_digest.is_none() {
            Some(PayloadCause::BlobMissingIdentity)
        } else {
            None
        };
        if let Some(cause) = malformed {
            let error = PayloadError::Damaged(cause);
            let detail = error.diagnostic_detail();
            self.opaque(frame, "blob", error.opaque_reason());
            if !self.sink_accepting() {
                return;
            }
            self.diag_native(
                error.diagnostic_code(BLOB_BUDGET_DIAGNOSTIC),
                error,
                detail,
                index,
            );
            return;
        }
        let pub_meta = declared_metadata
            .filter(|value| matches!(value, Value::Map(_)))
            .cloned();
        let encoded_len = d.map_or(0, cbor::ByteChunks::byte_len);
        let chain = match map_get(frame, "x") {
            Some(Value::Array(ids)) if !ids.is_empty() => {
                match payload::resolve_codecs(&self.catalog, ids) {
                    Ok(chain) => chain,
                    Err(error) => {
                        self.opaque(frame, "blob", error.opaque_reason());
                        if !self.sink_accepting() {
                            return;
                        }
                        let detail = error.diagnostic_detail();
                        self.diag_native(
                            error.diagnostic_code(BLOB_BUDGET_DIAGNOSTIC),
                            error,
                            detail,
                            index,
                        );
                        return;
                    }
                }
            }
            _ => Vec::new(),
        };

        if chain.iter().any(|codec| codec.cls == "encrypt") {
            let decoded = if self.content_key.is_some() {
                self.payload(frame, true, data)
                    .and_then(payload_bytes)
                    .map(|bytes| {
                        bytes.map(|bytes| (digest_str(&bytes), BlobBytes::Resident(bytes)))
                    })
            } else if let Some(bytes) = d {
                self.blob_digest(&chain, bytes)
                    .map(|digest| Some((digest, BlobBytes::Chunks(bytes))))
            } else {
                Err(PayloadError::Damaged(PayloadCause::TransformedNotBytes))
            };
            if !self.sink_accepting() {
                return;
            }
            match decoded {
                Ok(Some((digest, bytes))) => {
                    if let Some(meta) = pub_meta {
                        self.blob_meta_index
                            .set(&mut self.g.blob_meta, digest.clone(), meta);
                    }
                    self.blob_events.push((
                        index,
                        digest.clone(),
                        self.described.contains(&digest),
                    ));
                    self.emit_blob(
                        &digest,
                        true,
                        Some(bytes.chunks()),
                        if self.content_key.is_some() {
                            &[]
                        } else {
                            &chain
                        },
                        declared_metadata,
                        encoded_len,
                    );
                    if !self.sink_accepting() {
                        return;
                    }
                    if self.materialize {
                        self.blob_index.set(
                            &mut self.g.blobs,
                            digest.clone(),
                            BlobEntry::bytes(bytes.into_owned()),
                        );
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    let detail = error.diagnostic_detail();
                    if let Some(kind) = error.blob_refusal_kind() {
                        let (refused_digest, digest_computed) =
                            refused_identity(&chain, d, pub_meta.as_ref());
                        self.emit_blob_refusal(
                            (kind, &error),
                            refused_digest.as_deref(),
                            digest_computed,
                            declared_metadata,
                            encoded_len,
                            &detail,
                        );
                        if !self.sink_accepting() {
                            return;
                        }
                    }
                    self.opaque(frame, "blob", error.opaque_reason());
                    if !self.sink_accepting() {
                        return;
                    }
                    self.diag_native(
                        error.diagnostic_code(BLOB_BUDGET_DIAGNOSTIC),
                        error,
                        detail,
                        index,
                    );
                }
            }
            return;
        }

        if let Some(digest) = declared_digest {
            // A bounded sink must admit the eventual lazy decode now. Stream
            // through the transform chain without retaining the output so a
            // declared digest cannot defer a resource bomb until first use.
            if self
                .sink
                .as_deref()
                .is_some_and(StreamingSink::eagerly_validate_declared_blobs)
                && let Some(bytes) = d
                && let Err(error) = self.blob_digest(&chain, bytes)
            {
                if error.is_cancelled() {
                    return;
                }
                let detail = error.diagnostic_detail();
                if let Some(kind) = error.blob_refusal_kind() {
                    self.emit_blob_refusal(
                        (kind, &error),
                        Some(&digest),
                        false,
                        declared_metadata,
                        encoded_len,
                        &detail,
                    );
                    if !self.sink_accepting() {
                        return;
                    }
                }
                self.opaque(frame, "blob", error.opaque_reason());
                if !self.sink_accepting() {
                    return;
                }
                self.diag_native(
                    error.diagnostic_code(BLOB_BUDGET_DIAGNOSTIC),
                    error,
                    detail,
                    index,
                );
                return;
            }
            // A declared digest stores the wire bytes undecoded, so a payload
            // that cannot be a stream of its codec is refused here, by its
            // structure, instead of folding as sound and failing on first use.
            let wire: Option<Cow<'_, [u8]>> = d.map(|raw| {
                raw.contiguous().map_or_else(
                    || Cow::Owned(raw.flatten().copied().collect()),
                    Cow::Borrowed,
                )
            });
            if let Some(wire) = wire.as_deref()
                && let Err(error) = crate::codec::check_chain_structure(&chain, wire)
            {
                let error = PayloadError::from(error);
                let detail = error.diagnostic_detail();
                self.opaque(frame, "blob", error.opaque_reason());
                if !self.sink_accepting() {
                    return;
                }
                self.diag_native(
                    error.diagnostic_code(BLOB_BUDGET_DIAGNOSTIC),
                    error,
                    detail,
                    index,
                );
                return;
            }
            if let Some(meta) = pub_meta {
                self.blob_meta_index
                    .set(&mut self.g.blob_meta, digest.clone(), meta);
            }
            self.emit_blob(&digest, false, d, &chain, declared_metadata, encoded_len);
            if !self.sink_accepting() {
                return;
            }
            if let Some(wire) = wire
                && self.materialize
            {
                if chain.is_empty() {
                    self.blob_index.set(
                        &mut self.g.blobs,
                        digest.clone(),
                        BlobEntry::bytes(wire.into_owned()),
                    );
                } else {
                    self.blob_index.set(
                        &mut self.g.blobs,
                        digest.clone(),
                        BlobEntry::lazy(wire.into_owned(), chain),
                    );
                }
            }
            self.blob_events
                .push((index, digest.clone(), self.described.contains(&digest)));
            return;
        }

        let Some(wire_bytes) = d else {
            return;
        };
        let decoded = if self.materialize {
            self.payload(frame, true, data)
                .and_then(payload_bytes)
                .map(|bytes| bytes.map(|bytes| (digest_str(&bytes), BlobBytes::Resident(bytes))))
        } else {
            self.blob_digest(&chain, wire_bytes)
                .map(|digest| Some((digest, BlobBytes::Chunks(wire_bytes))))
        };
        if !self.sink_accepting() {
            return;
        }
        match decoded {
            Ok(Some((digest, bytes))) => {
                if let Some(meta) = pub_meta {
                    self.blob_meta_index
                        .set(&mut self.g.blob_meta, digest.clone(), meta);
                }
                self.blob_events
                    .push((index, digest.clone(), self.described.contains(&digest)));
                self.emit_blob(
                    &digest,
                    true,
                    Some(bytes.chunks()),
                    if self.materialize { &[] } else { &chain },
                    declared_metadata,
                    encoded_len,
                );
                if !self.sink_accepting() {
                    return;
                }
                if self.materialize {
                    self.blob_index.set(
                        &mut self.g.blobs,
                        digest.clone(),
                        BlobEntry::bytes(bytes.into_owned()),
                    );
                }
            }
            Ok(_) => {}
            Err(error) => {
                let detail = error.diagnostic_detail();
                if let Some(kind) = error.blob_refusal_kind() {
                    let (refused_digest, digest_computed) =
                        refused_identity(&chain, d, pub_meta.as_ref());
                    self.emit_blob_refusal(
                        (kind, &error),
                        refused_digest.as_deref(),
                        digest_computed,
                        declared_metadata,
                        encoded_len,
                        &detail,
                    );
                    if !self.sink_accepting() {
                        return;
                    }
                }
                self.opaque(frame, "blob", error.opaque_reason());
                if !self.sink_accepting() {
                    return;
                }
                self.diag_native(
                    error.diagnostic_code(BLOB_BUDGET_DIAGNOSTIC),
                    error,
                    detail,
                    index,
                );
            }
        }
    }

    fn blob_digest(
        &mut self,
        codecs: &[Codec],
        bytes: cbor::ByteChunks<'_>,
    ) -> Result<String, PayloadError> {
        if let Some(limit) = self
            .sink
            .as_deref()
            .and_then(StreamingSink::blob_encoded_limit)
            && bytes.byte_len() > limit
        {
            return Err(PayloadError::Budget(PayloadCause::EncodedBlobLimit {
                actual: bytes.byte_len(),
                limit,
            }));
        }
        let limit = self.decode_limit(true).unwrap_or(usize::MAX);
        if codecs.is_empty() && bytes.byte_len() > limit {
            let error = PayloadError::Budget(PayloadCause::DecodedBlobLimit {
                actual: bytes.byte_len(),
                limit,
            });
            self.report_decoded_refusal(true, &error);
            if !self.sink_accepting() {
                return Err(PayloadError::Cancelled);
            }
            return Err(error);
        }
        let work_limit = self
            .sink
            .as_deref()
            .and_then(StreamingSink::transform_work_limit)
            .unwrap_or(usize::MAX);
        let (mut reader, transform_work) = match crate::codec::decode_chain_reader_with_work_limit(
            codecs, bytes, limit, work_limit,
        ) {
            Ok(reader) => reader,
            Err(error) => {
                if error.work.total() > 0
                    && let Some(sink) = self.sink.as_deref_mut()
                {
                    sink.transform_work(error.work.total());
                    if !sink.continue_reading() {
                        return Err(PayloadError::Cancelled);
                    }
                }
                let cause = PayloadError::from(error.cause);
                if !error.work.refused() {
                    if error.work.total() > 0 {
                        self.report_accounted_decoded_refusal(true, &cause);
                    } else {
                        self.report_decoded_refusal(true, &cause);
                    }
                }
                if !self.sink_accepting() {
                    return Err(PayloadError::Cancelled);
                }
                return Err(cause);
            }
        };
        let mut hash = purrdf_hash::blake3::Hasher::new();
        let mut scratch = [0; 8192];
        let mut decoded_len = 0usize;
        loop {
            let count = match reader.read(&mut scratch) {
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Ok(count) => count,
                Err(error) => {
                    if transform_work.total() > 0
                        && let Some(sink) = self.sink.as_deref_mut()
                    {
                        sink.transform_work(transform_work.total());
                        if !sink.continue_reading() {
                            return Err(PayloadError::Cancelled);
                        }
                    }
                    let error = PayloadError::from(error);
                    if !transform_work.refused() {
                        if transform_work.total() > 0 {
                            self.report_accounted_decoded_refusal(true, &error);
                        } else {
                            self.report_decoded_refusal(true, &error);
                        }
                    }
                    if !self.sink_accepting() {
                        return Err(PayloadError::Cancelled);
                    }
                    return Err(error);
                }
            };
            if count == 0 {
                break;
            }
            decoded_len = decoded_len.saturating_add(count);
            hash.update(&scratch[..count]);
        }
        if let Some(sink) = self.sink.as_deref_mut() {
            if transform_work.total() > 0 {
                sink.transform_work(transform_work.total());
                if !sink.continue_reading() {
                    return Err(PayloadError::Cancelled);
                }
                sink.decoded_payload_accounted(true, decoded_len);
            } else {
                sink.decoded_payload(true, decoded_len);
            }
        }
        if !self.sink_accepting() {
            return Err(PayloadError::Cancelled);
        }
        Ok(digest_label(hash.finalize().as_bytes()))
    }

    fn h_meta(&mut self, payload: &Value) {
        if let Value::Map(entries) = payload {
            for (k, v) in entries {
                let key = k.as_text().map_or_else(|| format!("{k:?}"), str::to_string);
                if !self.g.meta.iter().any(|(existing, _)| existing == &key)
                    && let Some(sink) = self.sink.as_deref_mut()
                {
                    sink.metadata_entries(1);
                    if !sink.continue_reading() {
                        return;
                    }
                }
                self.g.set_meta(key, v.clone());
            }
        }
    }

    fn h_suppress(&mut self, payload: &Value) {
        let Value::Map(entries) = payload else { return };
        let Some(Value::Array(targets)) = map_get(entries, "targets") else {
            return;
        };
        let suppression = Suppression {
            targets: targets
                .iter()
                .filter(|t| matches!(t, Value::Map(_)))
                .cloned()
                .collect(),
            reason: map_get(entries, "reason")
                .and_then(Value::as_text)
                .map(str::to_string),
            by: map_get(entries, "by").and_then(as_idx),
        };
        self.with_sink(|segment_index, sink| sink.suppression(segment_index, &suppression));
        if !self.sink_accepting() {
            return;
        }
        if self.materialize {
            self.g.suppressions.push(suppression);
        }
    }

    /// Fold a self-contained snapshot (§10).
    ///
    /// Decode local term ids against the captured outer base through the same
    /// handlers and semantic checks as equivalent streamed frames. The source
    /// payload remains borrowed; rebasing never builds another CBOR tree.
    fn h_snapshot(&mut self, payload: ValueRef<'_>, index: u64) -> Result<(), PayloadError> {
        if !payload.is_map() {
            return Ok(());
        }
        let base = TermIdBase(self.terms().len());
        if let Some(terms) = payload.get("terms")? {
            self.h_terms(terms, index, base)?;
            if !self.sink_accepting() {
                return Ok(());
            }
        }
        if let Some(quads) = payload.get("quads")? {
            self.h_quads(quads, index, base)?;
            if !self.sink_accepting() {
                return Ok(());
            }
        }
        if let Some(reifies) = payload.get("reifies")? {
            if reifies.is_map() {
                self.diag(FoldError::ReifiesArray { snapshot: true }, index);
            } else if reifies.array()?.is_some() {
                self.h_reifies(reifies, index, base)?;
            }
            if !self.sink_accepting() {
                return Ok(());
            }
        }
        if let Some(annot) = payload.get("annot")? {
            self.h_annot(annot, index, base)?;
            if !self.sink_accepting() {
                return Ok(());
            }
        }
        if let Some(blobs) = payload.get("blobs")?
            && let Some(blobs) = blobs.map()?
        {
            let ceiling = self
                .sink
                .as_deref()
                .and_then(StreamingSink::embedded_blob_limit);
            for entry in blobs {
                let (_, value) = entry?;
                if let Some(bytes) = value.byte_chunks() {
                    let digest = crate::wire::digest_chunks(bytes);
                    if let Some(limit) = ceiling
                        && bytes.byte_len() > limit
                    {
                        let error = PayloadError::Budget(PayloadCause::SnapshotBlobLimit {
                            actual: bytes.byte_len(),
                            limit,
                        });
                        if let Some(sink) = self.sink.as_deref_mut() {
                            sink.embedded_blob_refused(bytes.byte_len(), limit);
                            if !sink.continue_reading() {
                                return Ok(());
                            }
                        }
                        let detail = error.diagnostic_detail();
                        self.emit_blob_refusal(
                            (BlobRefusalKind::ByteBudget, &error),
                            Some(&digest),
                            true,
                            None,
                            bytes.byte_len(),
                            &detail,
                        );
                        if !self.sink_accepting() {
                            return Ok(());
                        }
                        self.diag_native(
                            error.diagnostic_code(BLOB_BUDGET_DIAGNOSTIC),
                            error,
                            detail,
                            index,
                        );
                        if !self.sink_accepting() {
                            return Ok(());
                        }
                        continue;
                    }
                    if let Some(sink) = self.sink.as_deref_mut() {
                        sink.embedded_blob(bytes.byte_len());
                        if !sink.continue_reading() {
                            return Ok(());
                        }
                    }
                    if self.materialize {
                        self.blob_index.set(
                            &mut self.g.blobs,
                            digest.clone(),
                            BlobEntry::bytes(bytes.flatten().copied().collect()),
                        );
                    }
                    self.emit_blob(&digest, true, Some(bytes), &[], None, bytes.byte_len());
                    if !self.sink_accepting() {
                        return Ok(());
                    }
                }
            }
        }
        if !self.sink_accepting() {
            return Ok(());
        }
        if let Some(meta) = payload.get("meta")?
            && let Some(meta) = meta.map()?
        {
            for entry in meta {
                let (key, value) = entry?;
                let key = match key.text()? {
                    Some(text) => text.into_owned(),
                    None => format!("{:?}", key.to_value()?.as_ref()),
                };
                if !self.g.meta.iter().any(|(existing, _)| existing == &key)
                    && let Some(sink) = self.sink.as_deref_mut()
                {
                    sink.metadata_entries(1);
                    if !sink.continue_reading() {
                        return Ok(());
                    }
                }
                self.g.set_meta(key, value.to_value()?.into_owned());
            }
        }
        Ok(())
    }

    /// Record an intact `index` frame (§6.2) for the layout check (§3.3).
    ///
    /// The index stays an accelerator for the fold itself; only `count` and
    /// `head` are consumed here, as the covered-region boundary. A payload
    /// without a valid count/head pair is simply not an intact index.
    fn h_index(&mut self, payload: &Value, index: u64) {
        let Value::Map(entries) = payload else { return };
        let count = map_get(entries, "count")
            .and_then(as_i128)
            .and_then(|count| u64::try_from(count).ok());
        let head = map_get(entries, "head");
        if let (Some(count), Some(Value::Bytes(head))) = (count, head) {
            let mmr = match map_get(entries, "mmr") {
                Some(Value::Bytes(root)) => Some(root.clone()),
                _ => None,
            };
            self.index_records.push(IndexRecord {
                abs_index: index,
                count,
                head: head.clone(),
                mmr,
            });
        }
    }

    fn h_opaque(&mut self, payload: &Value) {
        if let Value::Map(entries) = payload {
            let id = match map_get(entries, "id") {
                Some(Value::Bytes(b)) => b.clone(),
                _ => Vec::new(),
            };
            self.push_opaque(OpaqueNode {
                id,
                frame_type: text_or(map_get(entries, "type"), "opaque").to_string(),
                reason: text_or(map_get(entries, "reason"), "unknown-codec").to_string(),
                sigstat: text_or(map_get(entries, "sigstat"), "none").to_string(),
                pub_meta: map_get(entries, "pub").cloned(),
                recipients: None,
            });
        }
    }

    // -- helpers ---------------------------------------------------------------

    fn opaque(&mut self, frame: &[(Value, Value)], ftype: &str, reason: &str) {
        let id = match map_get(frame, "id") {
            Some(Value::Bytes(b)) => b.clone(),
            _ => Vec::new(),
        };
        let sigstat = if map_get(frame, "sig").is_some() {
            "unverified"
        } else {
            "none"
        };
        let recipients = match map_get(frame, "to") {
            Some(Value::Array(items)) => Some(
                items
                    .iter()
                    .filter(|t| matches!(t, Value::Map(_)))
                    .cloned()
                    .collect(),
            ),
            _ => None,
        };
        self.push_opaque(OpaqueNode {
            id,
            frame_type: ftype.to_string(),
            reason: reason.to_string(),
            sigstat: sigstat.to_string(),
            pub_meta: map_get(frame, "pub").cloned(),
            recipients,
        });
    }
}

/// §3.1 boundary rule: a map carrying `"gts"` and lacking `"t"`.
pub(crate) fn is_header_item(item: &Value) -> bool {
    let inner = match item {
        Value::Tag(_, inner) => inner.as_ref(),
        other => other,
    };
    if let Value::Map(entries) = inner {
        map_get(entries, "gts").is_some() && map_get(entries, "t").is_none()
    } else {
        false
    }
}

/// Parse the header `"dct"` map (§5): named, uncompressed in-band dictionary
/// bytes that a catalog codec's `"dct"` param references by name.
fn header_dictionaries(header: &[(Value, Value)]) -> impl Iterator<Item = (&str, &[u8])> {
    map_get(header, "dct")
        .and_then(Value::as_map)
        .into_iter()
        .flatten()
        .filter_map(|(name, bytes)| Some((name.as_text()?, bytes.as_bytes()?)))
}

struct CodecFields<'a> {
    id: i128,
    name: &'a str,
    cls: &'a str,
    dct: Option<&'a [u8]>,
    level: Option<i32>,
}

/// Resolve codec fields and in-band dictionaries once for both generation 1
/// reading paths. A missing named dictionary drops the entire codec entry.
fn catalog_fields<'a, 'd>(
    header: &'a [(Value, Value)],
    dictionaries: &'d FastMap<&'a str, &'a [u8]>,
) -> impl Iterator<Item = CodecFields<'a>> + 'd
where
    'a: 'd,
{
    map_get(header, "cat")
        .and_then(Value::as_map)
        .into_iter()
        .flatten()
        .filter_map(move |(id, row)| {
            let id = as_i128(id)?;
            let fields = row.as_map()?;
            let dct = match map_get(fields, "dct") {
                Some(Value::Text(name)) => Some(*dictionaries.get(name.as_str())?),
                _ => None,
            };
            Some(CodecFields {
                id,
                dct,
                name: text_or(map_get(fields, "name"), ""),
                cls: text_or(map_get(fields, "cls"), "encode"),
                level: map_get(fields, "level")
                    .and_then(as_i128)
                    .and_then(|level| i32::try_from(level).ok()),
            })
        })
}

fn catalog_from(header: &[(Value, Value)]) -> FastMap<i128, Codec> {
    let dictionaries = header_dictionaries(header).collect();
    catalog_fields(header, &dictionaries)
        .map(|fields| {
            (
                fields.id,
                Codec {
                    name: fields.name.to_owned(),
                    cls: fields.cls.to_owned(),
                    dct: fields.dct.map(<[u8]>::to_vec),
                    level: fields.level,
                },
            )
        })
        .collect()
}

fn catalog_copy_work(header: &[(Value, Value)]) -> usize {
    let dictionaries = header_dictionaries(header).collect();
    catalog_fields(header, &dictionaries)
        .map(|fields| {
            fields
                .name
                .len()
                .saturating_add(fields.cls.len())
                .saturating_add(fields.dct.map_or(0, <[u8]>::len))
        })
        .fold(0usize, usize::saturating_add)
}

fn codec_copy_work(catalog: &FastMap<i128, Codec>, ids: &[Value]) -> usize {
    let mut work = 0usize;
    for id in ids {
        let Some(codec) = as_i128(id).and_then(|id| catalog.get(&id)) else {
            break;
        };
        work = work
            .saturating_add(codec.name.len())
            .saturating_add(codec.cls.len())
            .saturating_add(codec.dct.as_ref().map_or(0, Vec::len));
    }
    work
}

/// One catalog row exactly as it appears on the wire (§5, §8.5), keeping the
/// dictionary NAME the entry references rather than the resolved bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogRow {
    /// File-local catalog id.
    pub id: i64,
    /// Canonical codec name (§8.5 registry).
    pub name: String,
    /// `"encode"` | `"compress"` | `"encrypt"`.
    pub cls: String,
    /// Header `"dct"` key this entry binds to, if any.
    pub dct: Option<String>,
    /// Declared `level` parameter, if any.
    pub level: Option<i32>,
}

/// Everything a writer needs to APPEND to an existing segment rather than
/// starting a new one: the on-wire catalog, the in-band dictionaries, and the
/// current head id the next frame must reference as `"prev"`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SegmentAppendState {
    /// The last segment's catalog rows, ids included.
    pub catalog: Vec<CatalogRow>,
    /// The last segment's in-band dictionaries by name (§5 header `"dct"`).
    pub dicts: BTreeMap<String, Vec<u8>>,
    /// The id of the last item in the file — the `"prev"` of the next frame.
    pub head: Vec<u8>,
}

/// Recover [`SegmentAppendState`] from an existing GTS file.
///
/// Reads the LAST segment header (§3.1) and the id of the file's last item, so
/// a subsequent writer continues that one append-only chain instead of minting
/// a second header. Nothing is folded and no chain is verified here — this is
/// the authoring-side inverse of the header parse, not a reader.
///
/// # Errors
/// Returns an error when the file is empty, ends in a torn append, carries no
/// segment header, or its last item has no `"id"` — appending onto any of those
/// would silently break the chain.
pub fn segment_append_state(data: &[u8]) -> Result<SegmentAppendState, AppendError> {
    segment_append_state_unbounded(data)
}

/// Recover append state under an explicit whole-read resource contract.
///
/// # Errors
/// Returns the first resource refusal before parsing append state, followed by
/// the ordinary append-state refusals.
pub fn segment_append_state_with_limits(
    data: &[u8],
    limits: GtsReadLimits,
) -> Result<SegmentAppendState, AppendError> {
    check_read_limits(data, ReadOptions::new(true, None), limits)
        .map_err(AppendError::ReadLimit)?;
    segment_append_state_unbounded(data)
}

fn segment_append_state_unbounded(data: &[u8]) -> Result<SegmentAppendState, AppendError> {
    let (items, torn) = iter_items_with_error(data);
    if let Some(error) = torn {
        return Err(AppendError::Torn {
            offset: usize::try_from(error.offset)
                .expect("buffered item offsets fit the address space"),
            cause: error.cause,
        });
    }
    let Some(last_header) = items.iter().rposition(|(_, item)| is_header_item(item)) else {
        return Err(AppendError::MissingHeader);
    };
    let header = unwrap_header(&items[last_header].1).map_err(AppendError::Header)?;

    let mut catalog: Vec<CatalogRow> = Vec::new();
    if let Some(Value::Map(raw)) = map_get(header, "cat") {
        for (cid, entry) in raw {
            let (Some(cid), Value::Map(fields)) = (as_i128(cid), entry) else {
                return Err(AppendError::CatalogEntry {
                    id: cid.clone(),
                    entry: entry.clone(),
                });
            };
            let level = match map_get(fields, "level") {
                None => None,
                Some(value) => {
                    let raw = as_i128(value).ok_or_else(|| AppendError::CatalogLevel {
                        id: cid,
                        value: value.clone(),
                    })?;
                    Some(i32::try_from(raw).map_err(|_| AppendError::LevelRange {
                        id: cid,
                        actual: raw,
                    })?)
                }
            };
            catalog.push(CatalogRow {
                id: i64::try_from(cid).map_err(|_| AppendError::IdRange { actual: cid })?,
                name: text_or(map_get(fields, "name"), "").to_string(),
                cls: text_or(map_get(fields, "cls"), "encode").to_string(),
                dct: map_get(fields, "dct")
                    .and_then(Value::as_text)
                    .map(str::to_string),
                level,
            });
        }
    }
    catalog.sort_by_key(|row| row.id);

    let mut dicts: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    if let Some(Value::Map(entries)) = map_get(header, "dct") {
        for (name, bytes) in entries {
            let (Value::Text(name), Value::Bytes(bytes)) = (name, bytes) else {
                return Err(AppendError::DictionaryEntry {
                    name: name.clone(),
                    bytes: bytes.clone(),
                });
            };
            dicts.insert(name.clone(), bytes.clone());
        }
    }
    // Fail closed: every dictionary a catalog entry names must be present, or
    // frames appended against that entry would be undecodable.
    for row in &catalog {
        if let Some(name) = &row.dct
            && !dicts.contains_key(name)
        {
            return Err(AppendError::MissingDictionary {
                id: row.id,
                name: name.clone(),
            });
        }
    }

    let last = items.last().expect("a header item was found above");
    let entries = unwrap_header(&last.1).map_err(AppendError::Header)?;
    let head = match map_get(entries, "id") {
        Some(Value::Bytes(id)) => id.clone(),
        actual => {
            return Err(AppendError::MissingHead {
                actual: actual.cloned(),
            });
        }
    };
    Ok(SegmentAppendState {
        catalog,
        dicts,
        head,
    })
}

/// Read and fold a GTS file into a [`Graph`].
///
/// Verifies each segment's header genesis hash, every frame's self-`id`, and
/// the per-segment `prev` chain, recording diagnostics; damaged and
/// undecodable frames fold to opaque nodes (§7.6) rather than aborting.
/// Multi-segment files (§3.1) fold per segment and union BY TERM VALUE
/// (term-ids are segment-scoped; blank nodes stay segment-local).
///
/// With `allow_segments = false` the reader emulates a pre-§3.1 reader: a
/// segment boundary is a FATAL `SegmentBoundary` diagnostic and nothing past
/// it is folded (§16, vector 17). `expected_head`, when given, is compared
/// against the LAST segment's head; a mismatch records `TruncatedLog`.
///
/// # Examples
///
/// ```
/// use purrdf_gts::reader::read;
/// use purrdf_gts::writer::Writer;
///
/// let mut writer = Writer::new("purrdf.gts");
/// writer.add_blob(b"nine lives", Some("text/plain"), None);
///
/// let graph = read(&writer.into_bytes(), true, None);
/// assert!(graph.diagnostics.is_empty());
/// assert_eq!(graph.blobs.len(), 1);
///
/// // The reader is total: even empty input folds, recording a diagnostic
/// // instead of aborting.
/// let empty = read(&[], true, None);
/// assert_eq!(empty.diagnostics[0].code, "EmptyFile");
/// ```
pub fn read(data: &[u8], allow_segments: bool, expected_head: Option<&[u8]>) -> Graph {
    read_with_options(data, ReadOptions::new(allow_segments, expected_head))
}

/// Read and fold a GTS file using explicit options.
pub fn read_with_options(data: &[u8], options: ReadOptions<'_>) -> Graph {
    read_with_options_unbounded(data, options)
}

/// Read and fold a GTS file under one explicit whole-read resource contract.
///
/// The immutable input is first driven through the production streaming fold.
/// Only bytes that pass every ceiling are materialized by the compatibility
/// graph fold, so a refusal never returns a partial graph.
///
/// # Errors
/// Returns the first typed whole-read resource refusal.
pub fn read_with_limits(
    data: &[u8],
    options: ReadOptions<'_>,
    limits: GtsReadLimits,
) -> Result<Graph, GtsReadLimitError> {
    with_stable_content_keys(options, |options| {
        check_read_limits(data, options, limits)?;
        Ok(read_with_options_unbounded(data, options))
    })
}

fn read_with_options_unbounded(data: &[u8], options: ReadOptions<'_>) -> Graph {
    let (items, torn) = iter_items_with_error(data);
    if items.is_empty() {
        let mut g = Graph::default();
        let diagnostic = Diagnostic {
            cause: None,
            code: "EmptyFile".to_string(),
            detail: "no CBOR items".to_string(),
            frame_index: None,
        };
        g.diagnostics.push(match torn {
            Some(error) => diagnostic.with_native_cause(error),
            None => diagnostic.with_native_cause(FoldError::EmptyFile),
        });
        return g;
    }

    // Split into segments at header-shaped items (§3.1).
    let bounds: Vec<usize> = items
        .iter()
        .enumerate()
        .filter(|(_, (_, item))| is_header_item(item))
        .map(|(i, _)| i)
        .collect();
    if bounds.first() != Some(&0) {
        let mut g = Graph::default();
        g.diagnostics.push(
            Diagnostic {
                cause: None,
                code: "DamagedFrame".to_string(),
                detail: "first item is not a header".to_string(),
                frame_index: Some(0),
            }
            .with_native_cause(FoldError::FirstHeader),
        );
        return g;
    }
    if bounds.len() > 1 && !options.allow_segments {
        let mut g = read_segment(&items[..bounds[1]], 0, options.content_key);
        g.diagnostics.push(
            Diagnostic {
                cause: None,
                code: "SegmentBoundary".to_string(),
                detail: format!(
                    "segment boundary at item {} but reader is in pre-segment mode; \
                 remainder of file NOT folded (folding it with file-global \
                 term-ids would silently misfold — §16)",
                    bounds[1]
                ),
                frame_index: Some(bounds[1] as u64),
            }
            .with_native_cause(FoldError::SegmentBoundary {
                item: bounds[1] as u64,
            }),
        );
        return g;
    }

    let ends = bounds.iter().skip(1).copied().chain([items.len()]);
    // Each segment owns its term-id namespace. Unioning happens after segment
    // folds by semantic term value, which avoids silently treating equal
    // numeric ids from different segments as equal terms.
    let ranges: Vec<(usize, usize)> = bounds.iter().copied().zip(ends).collect();
    let folded = fold_segments(&items, &ranges, options.content_key);

    let mut g = union_folded_segments(folded);

    if let Some(expected) = options.expected_head {
        let last_head = g.segment_heads.last().cloned().unwrap_or_default();
        if last_head != expected {
            g.diagnostics.push(
                Diagnostic {
                    cause: None,
                    code: "TruncatedLog".to_string(),
                    detail: "observed head does not match expected head".to_string(),
                    frame_index: None,
                }
                .with_native_cause(FoldError::ExpectedHead {
                    actual: last_head,
                    expected: expected.to_vec(),
                }),
            );
        }
    }
    if let Some(error) = torn {
        g.diagnostics.push(
            Diagnostic {
                cause: None,
                code: "TornAppendError".to_string(),
                detail: error.to_string(),
                frame_index: None,
            }
            .with_native_cause(error),
        );
    }
    g
}

pub(crate) fn union_folded_segments(mut segments: Vec<Graph>) -> Graph {
    if segments.len() == 1 {
        segments.remove(0)
    } else {
        union_segments(&segments)
    }
}

/// Read a GTS file into a [`StreamingSink`] without constructing the final
/// union [`Graph`].
///
/// The same header id, frame id, `prev` chain, payload, and layout checks used
/// by [`read`] are applied while each segment is consumed. Events use
/// segment-local term ids; the returned [`StreamingReadResult`] carries the
/// final diagnostics, segment heads, profiles, and streamable-layout state.
pub fn read_to_sink(
    data: &[u8],
    allow_segments: bool,
    expected_head: Option<&[u8]>,
    sink: &mut dyn StreamingSink,
) -> StreamingReadResult {
    read_to_sink_with_options(data, ReadOptions::new(allow_segments, expected_head), sink)
}

/// Read a GTS file into a [`StreamingSink`] using explicit options.
///
/// This is an evented evidence path, not a promise that memory is independent
/// of segment graph complexity: each segment is still folded enough to apply
/// the same diagnostics and layout checks as [`read_with_options`].
pub fn read_to_sink_with_options(
    data: &[u8],
    options: ReadOptions<'_>,
    sink: &mut dyn StreamingSink,
) -> StreamingReadResult {
    if let Some(limit) = sink.encoded_input_limit()
        && data.len() > limit
    {
        sink.encoded_input_refused(data.len(), limit);
        return StreamingReadResult::default();
    }
    read_items(
        &mut SliceItems {
            remaining: data,
            offset: 0,
            maximum: sink.encoded_frame_limit(),
        },
        options,
        sink,
    )
}

/// Read into a streaming sink under one explicit whole-read resource contract.
///
/// The returned usage belongs to the complete accepted drive. A refusal stops
/// before finalizing the active segment and returns no partial result.
///
/// A sink that supplies [`StreamingSink::frame_scratch`] has the whole-read
/// admission pass spool transformed frames to that scratch. If the scratch fails
/// there, at open or while in use, the failure is not a limit refusal and this
/// function returns `Ok`: the read stops before the real drive, the sink's
/// [`StreamingSink::diagnostic`] receives one [`SCRATCH_FAILURE_DIAGNOSTIC`]
/// diagnostic carrying the original failure as its native cause, and the result
/// holds only that diagnostic. No other sink callback fires. A caller must treat
/// a non-empty `diagnostics` list in the result as a failed read.
///
/// # Errors
/// Returns the first typed whole-read resource refusal.
pub fn read_to_sink_with_limits(
    data: &[u8],
    options: ReadOptions<'_>,
    limits: GtsReadLimits,
    sink: &mut dyn StreamingSink,
) -> Result<(StreamingReadResult, GtsReadUsage), GtsReadLimitError> {
    let limits = limits_for_sink(limits, sink);
    with_stable_content_keys(options, |options| {
        let admitted =
            admission::check_read_limits_with_envelope(data, options, limits, Some(&mut *sink))?;
        if let Some(failure) = admitted.scratch_failure {
            let diagnostic = failure.diagnostic();
            sink.diagnostic(&diagnostic);
            return Ok((
                StreamingReadResult {
                    diagnostics: vec![diagnostic],
                    ..StreamingReadResult::default()
                },
                admitted.usage,
            ));
        }
        let envelope = admitted.envelope;
        let (result, mut usage, mut error) =
            read_to_sink_limited_with_envelope(data, options, limits, sink, envelope.work);
        merge_envelope_shape(&mut usage, envelope);
        if let Some(error) = error.as_mut() {
            merge_envelope_shape(&mut error.usage, envelope);
        }
        match error {
            Some(error) => Err(error),
            None => Ok((result, usage)),
        }
    })
}

fn limits_for_sink(mut limits: GtsReadLimits, sink: &dyn StreamingSink) -> GtsReadLimits {
    limits.encoded_input_bytes = limits
        .encoded_input_bytes
        .min(sink.encoded_input_limit().unwrap_or(usize::MAX));
    limits.encoded_frame_bytes = limits
        .encoded_frame_bytes
        .min(sink.encoded_frame_limit().unwrap_or(usize::MAX));
    limits.decoded_frame_bytes = limits
        .decoded_frame_bytes
        .min(sink.frame_decode_limit().unwrap_or(usize::MAX));
    limits
}

fn with_stable_content_keys<T>(
    options: ReadOptions<'_>,
    drive: impl FnOnce(ReadOptions<'_>) -> T,
) -> T {
    let decisions = std::cell::RefCell::new(FastMap::<String, Option<[u8; 32]>>::default());
    let resolver = |kid: &str| {
        if let Some(decision) = decisions.borrow().get(kid).copied() {
            return decision;
        }
        let decision = options.content_key.and_then(|source| source(kid));
        decisions.borrow_mut().insert(kid.to_owned(), decision);
        decision
    };
    let content_key = options
        .content_key
        .map(|_| &resolver as &ContentKeyResolver<'_>);
    drive(ReadOptions {
        allow_segments: options.allow_segments,
        expected_head: options.expected_head,
        content_key,
    })
}

/// Check a byte slice against the production reader without publishing events.
///
/// This is the admission step for transactional hosts that use caller-owned
/// dictionaries or storage after the complete artifact is accepted.
///
/// # Errors
/// Returns the first typed whole-read resource refusal.
pub fn check_read_limits(
    data: &[u8],
    options: ReadOptions<'_>,
    limits: GtsReadLimits,
) -> Result<GtsReadUsage, GtsReadLimitError> {
    admission::check_read_limits_with_envelope(data, options, limits, None)
        .map(|admitted| admitted.usage)
}

fn merge_envelope_shape(usage: &mut GtsReadUsage, envelope: GtsReadUsage) {
    usage.encoded_input_bytes = envelope.encoded_input_bytes;
    usage.items = usage.items.max(envelope.items);
    usage.largest_encoded_frame_bytes = usage
        .largest_encoded_frame_bytes
        .max(envelope.largest_encoded_frame_bytes);
}

fn check_sequence_envelope(
    data: &[u8],
    limits: GtsReadLimits,
) -> Result<GtsReadUsage, GtsReadLimitError> {
    if data.len() > limits.encoded_input_bytes {
        return Err(GtsReadLimitError::input(data.len(), limits));
    }
    let mut source = SliceItems {
        remaining: data,
        offset: 0,
        maximum: Some(limits.encoded_frame_bytes),
    };
    let mut usage = GtsReadUsage {
        encoded_input_bytes: data.len(),
        ..GtsReadUsage::default()
    };
    loop {
        let (_, start, end) = match source.next() {
            Ok(Some(item)) => item,
            Ok(None) | Err(ItemError::Torn(_)) => break,
            Err(ItemError::Limit { required, limit }) => {
                usage.largest_encoded_frame_bytes = usage.largest_encoded_frame_bytes.max(required);
                usage.work = usage.work.saturating_add(required);
                return Err(GtsReadLimitError {
                    resource: GtsReadResource::EncodedFrameBytes,
                    required,
                    limit,
                    usage,
                });
            }
            Err(ItemError::Dictionary(error)) => {
                unreachable!("slice sequence admission has no dictionary storage: {error}")
            }
        };
        let encoded = usize::try_from(end.saturating_sub(start)).unwrap_or(usize::MAX);
        usage.items = usage.items.saturating_add(1);
        usage.largest_encoded_frame_bytes = usage.largest_encoded_frame_bytes.max(encoded);
        usage.work = usage.work.saturating_add(encoded.saturating_add(1));
        if usage.work > limits.work {
            return Err(GtsReadLimitError {
                resource: GtsReadResource::Work,
                required: usage.work,
                limit: limits.work,
                usage,
            });
        }
        if usage.items > limits.items {
            return Err(GtsReadLimitError {
                resource: GtsReadResource::Items,
                required: usage.items,
                limit: limits.items,
                usage,
            });
        }
    }
    Ok(usage)
}

fn read_to_sink_limited_with_envelope(
    data: &[u8],
    options: ReadOptions<'_>,
    limits: GtsReadLimits,
    sink: &mut dyn StreamingSink,
    envelope_work: usize,
) -> (StreamingReadResult, GtsReadUsage, Option<GtsReadLimitError>) {
    if data.len() > limits.encoded_input_bytes {
        let error = GtsReadLimitError::input(data.len(), limits);
        let diagnostic = error.diagnostic();
        sink.diagnostic(&diagnostic);
        return (
            StreamingReadResult {
                diagnostics: vec![diagnostic],
                ..StreamingReadResult::default()
            },
            error.usage,
            Some(error),
        );
    }
    let mut limiter =
        read_limits::ReadLimiter::with_admitted_envelope(sink, limits, data.len(), envelope_work);
    let mut result = read_items(
        &mut SliceItems {
            remaining: data,
            offset: 0,
            maximum: Some(limits.encoded_frame_bytes),
        },
        options,
        &mut limiter,
    );
    let usage = limiter.usage();
    let error = limiter.take_error();
    if let Some(error) = &error {
        result.diagnostics.push(error.diagnostic());
    }
    (result, usage, error)
}

/// Read through the production fold with caller-owned dictionary storage.
///
/// Accepted terms retain their original segment-local ids and reach
/// [`StreamingSink::stored_term`] with their admission owners. The reader does
/// not retain a resident term vector on this path. Frame buffers, validation
/// sidecars and the caller's output are separate resources; external term
/// storage alone does not claim that those resources are bounded.
///
/// # Errors
/// Returns original dictionary storage, admission and cancellation failures.
/// A missing admitted entry or unsupported sink is a hard failure, never a
/// resident fallback or a shortened successful result.
pub fn read_to_sink_with_dictionary(
    data: &[u8],
    options: ReadOptions<'_>,
    dictionary: &mut dyn TermStorage,
    sink: &mut dyn StreamingSink,
) -> Result<StreamingReadResult, DictionaryError> {
    read_to_sink_with_dictionary_inner(data, options, dictionary, sink, true)
}

fn read_to_sink_with_dictionary_inner(
    data: &[u8],
    options: ReadOptions<'_>,
    dictionary: &mut dyn TermStorage,
    sink: &mut dyn StreamingSink,
    commit_storage: bool,
) -> Result<StreamingReadResult, DictionaryError> {
    let limits = dictionary.limits()?;
    if let Some(limit) = sink.encoded_input_limit()
        && data.len() > limit
    {
        sink.encoded_input_refused(data.len(), limit);
        return Err(DictionaryError::Limit {
            resource: "encoded-input-bytes",
            required: data.len(),
            limit,
        });
    }
    read_items_stored(
        &mut SliceItems {
            remaining: data,
            offset: 0,
            maximum: Some(
                limits
                    .encoded_frame_bytes
                    .min(sink.encoded_frame_limit().unwrap_or(usize::MAX)),
            ),
        },
        options,
        sink,
        Some(dictionary),
        commit_storage,
    )
}

/// Read through caller-owned dictionary storage after whole-read admission.
///
/// The immutable input is preflighted without publishing sink events or
/// mutating dictionary storage. Ordinary dictionary limits remain independent.
///
/// # Errors
/// Returns the first whole-read refusal as a dictionary limit, followed by the
/// original dictionary storage, admission and cancellation failures. A failure
/// of the sink's frame scratch during admission is returned as
/// [`DictionaryError::Io`] with the original failure as its source, before any
/// sink callback or storage mutation.
pub fn read_to_sink_with_dictionary_and_limits(
    data: &[u8],
    options: ReadOptions<'_>,
    read_limits: GtsReadLimits,
    dictionary: &mut dyn TermStorage,
    sink: &mut dyn StreamingSink,
) -> Result<StreamingReadResult, DictionaryError> {
    let read_limits = limits_for_sink(read_limits, sink);
    with_stable_content_keys(options, |options| {
        let admitted = admission::check_read_limits_with_envelope(
            data,
            options,
            read_limits,
            Some(&mut *sink),
        )
        .map_err(|error| dictionary_read_limit(&error))?;
        if let Some(failure) = &admitted.scratch_failure {
            return Err(failure.dictionary_error());
        }
        let envelope = admitted.envelope;
        let mut limiter = read_limits::ReadLimiter::with_admitted_envelope(
            sink,
            read_limits,
            data.len(),
            envelope.work,
        );
        let result =
            read_to_sink_with_dictionary_inner(data, options, dictionary, &mut limiter, false)?;
        if let Some(error) = limiter.take_error() {
            return Err(dictionary_read_limit(&error));
        }
        if limiter.continue_reading() && result_allows_storage_commit(&result) {
            dictionary.commit()?;
        }
        Ok(result)
    })
}

fn dictionary_read_limit(error: &GtsReadLimitError) -> DictionaryError {
    DictionaryError::Limit {
        resource: error.resource.label(),
        required: error.required,
        limit: error.limit,
    }
}

fn result_allows_storage_commit(result: &StreamingReadResult) -> bool {
    result.torn.is_none()
        && !result
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "TruncatedLog")
}

struct StreamingCountingReader<R> {
    inner: R,
    pos: u64,
    clean_eof: bool,
    address_exhausted: Option<(u64, usize)>,
    maximum: Option<usize>,
    input_maximum: Option<u64>,
}

struct ItemWindow<'a, R> {
    source: &'a mut R,
    remaining: usize,
    maximum: usize,
}

impl<R: Read> Read for ItemWindow<'_, R> {
    fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        if self.remaining == 0 {
            return Err(purrdf_hash::error::io_error(
                std::io::ErrorKind::Other,
                DictionaryError::Limit {
                    resource: "encoded-frame-bytes",
                    required: self.maximum.saturating_add(1),
                    limit: self.maximum,
                },
            ));
        }
        let width = self.remaining.min(output.len());
        let count = self.source.read(&mut output[..width])?;
        self.remaining = self.remaining.saturating_sub(count);
        Ok(count)
    }
}

impl<R: Read> Read for StreamingCountingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let read = if let Some(maximum) = self.input_maximum {
            let remaining = maximum.saturating_sub(self.pos);
            if remaining == 0 {
                let mut probe = [0u8; 1];
                let read = read_retry(&mut self.inner, &mut probe)?;
                if read == 0 {
                    return Ok(0);
                }
                return Err(purrdf_hash::error::io_error(
                    std::io::ErrorKind::Other,
                    DictionaryError::Limit {
                        resource: "encoded-input-bytes",
                        required: usize::try_from(maximum)
                            .unwrap_or(usize::MAX)
                            .saturating_add(1),
                        limit: usize::try_from(maximum).unwrap_or(usize::MAX),
                    },
                ));
            }
            let width = usize::try_from(remaining)
                .unwrap_or(usize::MAX)
                .min(buf.len());
            read_retry(&mut self.inner, &mut buf[..width])?
        } else {
            read_retry(&mut self.inner, buf)?
        };
        self.pos = match self.pos.checked_add(read as u64) {
            Some(position) => position,
            None => {
                self.address_exhausted = Some((self.pos, read));
                return Err(purrdf_hash::error::io_error(
                    std::io::ErrorKind::Other,
                    FoldError::ByteOffset {
                        position: self.pos,
                        read,
                    },
                ));
            }
        };
        Ok(read)
    }
}

fn read_retry(reader: &mut impl Read, output: &mut [u8]) -> std::io::Result<usize> {
    loop {
        match reader.read(output) {
            Err(cause) if cause.kind() == std::io::ErrorKind::Interrupted => {}
            result => return result,
        }
    }
}

#[derive(Default)]
struct BoundedTailOutcome {
    torn: Option<TornAppendError>,
    drain: Option<purrdf_hash::error::IoFailure>,
}

fn finish_bounded_input<R: Read>(
    reader: &mut StreamingCountingReader<R>,
    sink: &mut dyn StreamingSink,
    scan_items: bool,
) -> BoundedTailOutcome {
    if reader.clean_eof || !sink.continue_reading() {
        return BoundedTailOutcome::default();
    }
    let mut torn = None;
    if scan_items {
        loop {
            match reader.next() {
                Ok(Some((_, start, end))) => {
                    sink.item(usize::try_from(end.saturating_sub(start)).unwrap_or(usize::MAX));
                    if !sink.continue_reading() {
                        return BoundedTailOutcome::default();
                    }
                }
                Ok(None) => return BoundedTailOutcome::default(),
                Err(ItemError::Dictionary(DictionaryError::Limit {
                    resource: "encoded-input-bytes",
                    required,
                    limit,
                })) => {
                    sink.encoded_input_refused(required, limit);
                    return BoundedTailOutcome::default();
                }
                Err(
                    ItemError::Dictionary(DictionaryError::Limit {
                        resource: "encoded-frame-bytes",
                        required,
                        limit,
                    })
                    | ItemError::Limit { required, limit },
                ) => {
                    sink.encoded_frame_refused(required, limit);
                    return BoundedTailOutcome::default();
                }
                Err(ItemError::Torn(error)) => {
                    torn = Some(error);
                    break;
                }
                Err(ItemError::Dictionary(_)) => return BoundedTailOutcome::default(),
            }
        }
    }
    let mut buffer = [0u8; 8192];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => return BoundedTailOutcome { torn, drain: None },
            Ok(_) => {}
            Err(cause) => {
                if let Some(DictionaryError::Limit {
                    resource: "encoded-input-bytes",
                    required,
                    limit,
                }) = dictionary_cause(&cause)
                {
                    sink.encoded_input_refused(required, limit);
                    return BoundedTailOutcome { torn, drain: None };
                }
                return BoundedTailOutcome {
                    torn,
                    drain: Some(cause.into()),
                };
            }
        }
    }
}

fn push_bounded_tail_diagnostic(
    result: &mut StreamingReadResult,
    sink: &mut dyn StreamingSink,
    offset: u64,
    cause: impl purrdf_hash::error::NativeError + 'static,
) {
    result.torn.get_or_insert(offset);
    let detail = cause.to_string();
    push_result_diagnostic(
        result,
        sink,
        Diagnostic {
            cause: None,
            code: "TornAppendError".to_owned(),
            detail,
            frame_index: None,
        }
        .with_native_cause(cause),
    );
}

fn push_bounded_tail_drain_diagnostic(
    result: &mut StreamingReadResult,
    sink: Option<&mut dyn StreamingSink>,
    offset: u64,
    cause: purrdf_hash::error::IoFailure,
    follows_torn_item: bool,
) {
    result.torn.get_or_insert(offset);
    let detail = cause.to_string();
    let diagnostic = Diagnostic {
        cause: None,
        code: if follows_torn_item {
            "TailDrainError"
        } else {
            "TornAppendError"
        }
        .to_owned(),
        detail,
        frame_index: None,
    }
    .with_native_cause(cause);
    if let Some(sink) = sink {
        push_result_diagnostic(result, sink, diagnostic);
    } else {
        result.diagnostics.push(diagnostic);
    }
}

fn next_stream_item<R: Read>(
    reader: &mut StreamingCountingReader<R>,
) -> Result<Option<(StreamItem<'_>, u64, u64)>, TornAppendError> {
    let start = reader.pos;
    let decoded = match reader.maximum {
        Some(maximum) => cbor::read_encoded_from(
            &mut ItemWindow {
                source: &mut *reader,
                remaining: maximum,
                maximum,
            },
            cbor::Limits::DEFAULT,
        ),
        None => cbor::read_encoded_from(&mut *reader, cbor::Limits::DEFAULT),
    };
    match decoded.and_then(|item| {
        item.map(|item| encoded_frame::classify(encoded_frame::FrameItem::Owned(item)))
            .transpose()
    }) {
        Ok(Some(item)) => Ok(Some((item, start, reader.pos))),
        Ok(None) => {
            // Tail admission is for a fold that stopped before reaching EOF.
            // Do not read again after the source ended between complete items.
            reader.clean_eof = true;
            Ok(None)
        }
        Err(cause) => Err(TornAppendError {
            offset: start,
            cause,
        }),
    }
}

enum ItemError {
    Torn(TornAppendError),
    Dictionary(DictionaryError),
    Limit { required: usize, limit: usize },
}

fn dictionary_cause(error: &(dyn std::error::Error + 'static)) -> Option<DictionaryError> {
    let mut cause = Some(error);
    while let Some(found) = cause {
        if let Some(dictionary) = found.downcast_ref::<DictionaryError>() {
            return Some(dictionary.clone());
        }
        cause = found.source();
    }
    None
}

impl From<TornAppendError> for ItemError {
    fn from(error: TornAppendError) -> Self {
        match dictionary_cause(&error) {
            Some(
                dictionary @ DictionaryError::Limit {
                    resource: "encoded-input-bytes",
                    ..
                },
            ) => return Self::Dictionary(dictionary),
            Some(DictionaryError::Limit {
                resource: "encoded-frame-bytes",
                required,
                limit,
            }) => return Self::Limit { required, limit },
            _ => {}
        }
        Self::Torn(error)
    }
}

trait ItemSource {
    fn next(&mut self) -> Result<Option<(StreamItem<'_>, u64, u64)>, ItemError>;
    fn address_exhausted(&self) -> Option<(u64, usize)> {
        None
    }
}

impl<R: Read> ItemSource for StreamingCountingReader<R> {
    fn next(&mut self) -> Result<Option<(StreamItem<'_>, u64, u64)>, ItemError> {
        next_stream_item(self).map_err(ItemError::from)
    }
    fn address_exhausted(&self) -> Option<(u64, usize)> {
        self.address_exhausted
    }
}

struct SliceItems<'a> {
    remaining: &'a [u8],
    offset: u64,
    maximum: Option<usize>,
}

impl<'a> SliceItems<'a> {
    fn next_with<I, T>(
        &mut self,
        prefix: impl FnOnce(&'a [u8]) -> Result<(I, usize), cbor::DecodeError>,
        classify: impl FnOnce(I) -> Result<T, cbor::DecodeError>,
    ) -> Result<Option<(T, u64, u64)>, ItemError> {
        if self.remaining.is_empty() {
            return Ok(None);
        }
        let start = self.offset;
        let length = self.maximum.map_or(self.remaining.len(), |maximum| {
            maximum.min(self.remaining.len())
        });
        let (item, used) = match prefix(&self.remaining[..length]) {
            Ok(item) => item,
            Err(cause) => {
                if self
                    .maximum
                    .is_some_and(|maximum| self.remaining.len() > maximum)
                    && cause.kind() == cbor::DecodeErrorKind::Truncated
                {
                    return Err(ItemError::Limit {
                        required: length.saturating_add(1),
                        limit: length,
                    });
                }
                return Err(TornAppendError {
                    offset: start,
                    cause,
                }
                .into());
            }
        };
        let item = classify(item).map_err(|cause| TornAppendError {
            offset: start,
            cause,
        })?;
        self.remaining = &self.remaining[used..];
        self.offset += used as u64;
        Ok(Some((item, start, self.offset)))
    }
}

impl ItemSource for SliceItems<'_> {
    fn next(&mut self) -> Result<Option<(StreamItem<'_>, u64, u64)>, ItemError> {
        self.next_with(
            |bytes| cbor::borrowed_prefix(bytes, cbor::Limits::DEFAULT),
            |item| encoded_frame::classify(encoded_frame::FrameItem::Borrowed(item)),
        )
    }
}

struct ExternalTerms<'a> {
    storage: std::cell::RefCell<&'a mut dyn TermStorage>,
    segment: u64,
    count: std::cell::Cell<usize>,
    limits: DictionaryLimits,
}

impl StoredTerms for ExternalTerms<'_> {
    fn limits(&self) -> DictionaryLimits {
        self.limits
    }
    fn len(&self) -> usize {
        self.count.get()
    }

    fn get(&self, id: usize) -> Result<Option<TermLease>, DictionaryError> {
        if id >= self.count.get() {
            return Ok(None);
        }
        let key = TermKey {
            segment: self.segment,
            term: id,
        };
        let mut storage = self.storage.borrow_mut();
        storage.checkpoint(1)?;
        storage
            .get(key)?
            .map(Some)
            .ok_or(DictionaryError::Missing(key))
    }

    fn append(&self, term: &Term) -> Result<TermLease, DictionaryError> {
        let key = TermKey {
            segment: self.segment,
            term: self.count.get(),
        };
        let next = key
            .term
            .checked_add(1)
            .ok_or(purrdf_lex::allocation::StorageError::SizeOverflow)?;
        let mut storage = self.storage.borrow_mut();
        storage.checkpoint(1)?;
        let lease = storage.introduce(key, term)?;
        self.count.set(next);
        Ok(lease)
    }

    fn bind_first(&self, id: usize, triple: crate::model::Triple3) -> Result<(), DictionaryError> {
        let mut storage = self.storage.borrow_mut();
        storage.checkpoint(1)?;
        storage.bind_first(
            TermKey {
                segment: self.segment,
                term: id,
            },
            triple,
        )
    }
}

enum ProcessError {
    Decode(cbor::DecodeError),
    Dictionary(DictionaryError),
}

purrdf_lex::variant_from!(ProcessError {
    Decode(cbor::DecodeError),
    Dictionary(DictionaryError),
});

struct ActiveStreamingSegment {
    g: Graph,
    // These owners outlive every validation callback in the segment, then drop
    // before the resolver flushes it on the next segment's first RDF event.
    shared_terms: Vec<Arc<Term>>,
    external_term_count: usize,
    header: Vec<(Value, Value)>,
    expected_prev: Vec<u8>,
    frame_ids: Vec<Vec<u8>>,
    index_offset: u64,
    segment_index: u64,
    valid_header: bool,
    provenance: crate::compact::ProvenanceSubjects,
    catalog: FastMap<i128, Codec>,
    blob_index: DigestIndex,
    blob_meta_index: DigestIndex,
    index_records: Vec<IndexRecord>,
    described: FastSet<String>,
    blob_events: Vec<(u64, String, bool)>,
    // Carried across this segment's frames (each frame gets a fresh `Folder`)
    // so the ambiguity check runs once the whole segment has been seen.
    rebound_reifiers: Vec<(usize, u64)>,
    // Carried across frames for the same reason: it indexes the whole
    // segment's terms and reifier rows, not one frame's.
    reifier_index: ReifierIndex,
}

impl ActiveStreamingSegment {
    fn retained_entries(&self) -> usize {
        [
            header_retained_entries(&self.header),
            self.frame_ids.len(),
            self.catalog.len(),
            self.index_records.len(),
            self.described.len(),
            self.blob_events.len(),
            self.rebound_reifiers.len(),
            self.reifier_index.retained_entries(),
            self.provenance.retained_entries(),
            self.g.blob_meta.len().saturating_mul(2),
            self.g.meta.len(),
            self.g.diagnostics.len(),
            self.g.segment_heads.len(),
            self.g.segment_profiles.len(),
            self.g.segment_meta.len(),
            self.g.segment_streamable.len(),
            self.g.opaque.len(),
            self.g.signatures.len(),
            self.g.suppressions.len(),
        ]
        .into_iter()
        .fold(0usize, usize::saturating_add)
    }

    fn new(
        raw_header: Value,
        index_offset: u64,
        segment_index: u64,
        sink: &mut dyn StreamingSink,
    ) -> Self {
        let mut g = Graph::default();
        let mut sink_slot = Some(sink);
        let mut header = Vec::new();
        let mut expected_prev = Vec::new();
        let mut valid_header = false;
        match crate::wire::into_header(raw_header) {
            Ok(entries) => {
                header = entries;
                valid_header = true;
                let stored_hid: Option<Vec<u8>> = match map_get(&header, "id") {
                    Some(Value::Bytes(b)) => Some(b.clone()),
                    _ => None,
                };
                if stored_hid.as_deref() != Some(&header_id(&header)[..]) {
                    push_diagnostic(
                        &mut g,
                        &mut sink_slot,
                        Diagnostic {
                            cause: None,
                            code: "DamagedFrame".to_string(),
                            detail: "header self-hash mismatch".to_string(),
                            frame_index: Some(index_offset),
                        }
                        .with_native_cause(FoldError::HeaderHash {
                            stored: stored_hid.clone(),
                            computed: header_id(&header),
                        }),
                    );
                }
                if sink_slot
                    .as_deref()
                    .is_none_or(StreamingSink::continue_reading)
                    && (map_get(&header, "gts").and_then(Value::as_text) != Some(MAGIC)
                        || map_get(&header, "v").and_then(as_i128) != Some(i128::from(VERSION)))
                {
                    push_diagnostic(
                        &mut g,
                        &mut sink_slot,
                        Diagnostic {
                            cause: None,
                            code: "DamagedFrame".to_string(),
                            detail: format!(
                                "unsupported header magic/version {:?}/{:?}",
                                map_get(&header, "gts"),
                                map_get(&header, "v")
                            ),
                            frame_index: Some(index_offset),
                        }
                        .with_native_cause(FoldError::HeaderVersion {
                            magic: map_get(&header, "gts").cloned(),
                            version: map_get(&header, "v").cloned(),
                        }),
                    );
                }
                expected_prev = stored_hid.unwrap_or_default();
            }
            Err(e) => {
                push_diagnostic(
                    &mut g,
                    &mut sink_slot,
                    Diagnostic {
                        cause: None,
                        code: "DamagedFrame".to_string(),
                        detail: format!("invalid header: {e}"),
                        frame_index: Some(index_offset),
                    }
                    .with_native_cause(e),
                );
            }
        }
        let catalog = if valid_header
            && sink_slot
                .as_deref()
                .is_none_or(StreamingSink::continue_reading)
        {
            let accepting = sink_slot.is_none_or(|sink| {
                sink.work(catalog_copy_work(&header));
                sink.continue_reading()
            });
            if accepting {
                catalog_from(&header)
            } else {
                FastMap::default()
            }
        } else {
            FastMap::default()
        };
        Self {
            g,
            shared_terms: Vec::new(),
            external_term_count: 0,
            header,
            expected_prev,
            frame_ids: Vec::new(),
            index_offset,
            segment_index,
            valid_header,
            provenance: crate::compact::ProvenanceSubjects::default(),
            catalog,
            blob_index: DigestIndex::default(),
            blob_meta_index: DigestIndex::default(),
            index_records: Vec::new(),
            described: FastSet::default(),
            blob_events: Vec::new(),
            rebound_reifiers: Vec::new(),
            reifier_index: ReifierIndex::default(),
        }
    }

    fn process_frame<'k>(
        &mut self,
        raw: BorrowedItem<'_>,
        abs_index: u64,
        range: ByteRange,
        sink: &mut dyn StreamingSink,
        content_key: Option<&'k ContentKeyResolver<'k>>,
        dictionary: Option<&mut dyn TermStorage>,
    ) -> Result<(), ProcessError> {
        if !self.valid_header {
            return Ok(());
        }
        let mut parsed = encoded_frame::Frame::new(raw)?;
        let external_terms = dictionary
            .map(|storage| {
                Ok::<_, DictionaryError>(ExternalTerms {
                    limits: storage.limits()?,
                    storage: std::cell::RefCell::new(storage),
                    segment: self.segment_index,
                    count: std::cell::Cell::new(self.external_term_count),
                })
            })
            .transpose()?;
        let raw = &parsed.metadata;
        // Captured before any push below — the zero-based index of THIS
        // frame within the segment (mirrors `collect_frames` in
        // `replication.rs`).
        let frame_index = self.frame_ids.len() as u64;
        let catalog = std::mem::take(&mut self.catalog);
        let blob_index = std::mem::take(&mut self.blob_index);
        let blob_meta_index = std::mem::take(&mut self.blob_meta_index);
        let index_records = std::mem::take(&mut self.index_records);
        let described = std::mem::take(&mut self.described);
        let blob_events = std::mem::take(&mut self.blob_events);
        let rebound_reifiers = std::mem::take(&mut self.rebound_reifiers);
        let reifier_index = std::mem::take(&mut self.reifier_index);
        let mut folder = Folder {
            g: &mut self.g,
            shared_terms: Some(&mut self.shared_terms),
            stored_terms: external_terms
                .as_ref()
                .map(|terms| terms as &dyn StoredTerms),
            dictionary_failure: None,
            sink: Some(sink),
            content_key,
            segment_index: self.segment_index,
            materialize: false,
            streamable: map_get(&self.header, "layout").and_then(Value::as_text)
                == Some("streamable"),
            provenance: std::mem::take(&mut self.provenance),
            catalog,
            blob_index,
            blob_meta_index,
            index_records,
            described,
            blob_events,
            rebound_reifiers,
            reifier_index,
        };
        // `sink.frame()` is fired for THIS frame before any of its rows are
        // folded (the `StreamingSink::frame` contract), so index builders can
        // attribute the rows that follow to this frame's provenance.
        if let Value::Map(frame) = raw {
            let stored_id: Option<&Vec<u8>> = match map_get(frame, "id") {
                Some(Value::Bytes(b)) => Some(b),
                _ => None,
            };
            let computed = parsed
                .computed
                .take()
                .expect("an encoded map has its canonical content ID");
            let ftype = text_or(map_get(frame, "t"), "").to_string();
            if stored_id.map(|b| &b[..]) != Some(&computed[..]) {
                let ctx_id = stored_id.cloned().unwrap_or_else(|| computed.clone());
                folder.with_sink(|segment_index, sink| {
                    sink.frame(FrameContext {
                        segment_index,
                        frame_index,
                        content_id: &ctx_id,
                        range,
                        frame_type: &ftype,
                        valid: false,
                    });
                });
                if folder.sink_accepting() {
                    folder.diag(
                        FoldError::SelfHash {
                            stored: stored_id.cloned(),
                            computed: computed.clone(),
                        },
                        abs_index,
                    );
                    if !folder.sink_accepting() {
                        return Ok(());
                    }
                    folder.opaque(frame, &ftype, "damaged");
                    if !folder.sink_accepting() {
                        return Ok(());
                    }
                    self.expected_prev = stored_id.cloned().unwrap_or(computed);
                    self.frame_ids.push(self.expected_prev.clone());
                }
            } else {
                let prev_ok = matches!(map_get(frame, "prev"),
                    Some(Value::Bytes(b)) if *b == self.expected_prev);
                folder.with_sink(|segment_index, sink| {
                    sink.frame(FrameContext {
                        segment_index,
                        frame_index,
                        content_id: &computed,
                        range,
                        frame_type: &ftype,
                        valid: prev_ok,
                    });
                });
                if folder.sink_accepting() {
                    if !prev_ok {
                        folder.diag(
                            FoldError::Previous {
                                actual: map_get(frame, "prev")
                                    .and_then(Value::as_bytes)
                                    .map(<[u8]>::to_vec),
                                expected: self.expected_prev.clone(),
                            },
                            abs_index,
                        );
                    }
                    if !folder.sink_accepting() {
                        return Ok(());
                    }
                    self.expected_prev.clone_from(&computed);
                    self.frame_ids.push(self.expected_prev.clone());
                    if let Some(sig) = map_get(frame, "sig") {
                        let (status, cose) = match sig {
                            Value::Bytes(b) => ("unverified", Some(b.clone())),
                            _ => ("invalid", None),
                        };
                        folder.push_signature(Signature {
                            frame_id: computed.clone(),
                            kid: None,
                            status: status.to_string(),
                            cose,
                            packaging: crate::compact::packaging_role(
                                &folder.provenance,
                                text_or(map_get(frame, "t"), ""),
                                folder.streamable,
                            ),
                        });
                    }
                    if folder.sink_accepting() {
                        let data = if parsed.borrowed_data {
                            parsed.data
                        } else {
                            map_get(frame, "d").map(ValueRef::Owned)
                        };
                        folder.fold_frame(frame, abs_index, data);
                    }
                }
            }
        } else {
            folder.with_sink(|segment_index, sink| {
                sink.frame(FrameContext {
                    segment_index,
                    frame_index,
                    content_id: &[],
                    range,
                    frame_type: "<non-map>",
                    valid: false,
                });
            });
            if folder.sink_accepting() {
                folder.diag(FoldError::FrameMap, abs_index);
                if folder.sink_accepting() {
                    self.frame_ids.push(Vec::new());
                }
            }
        }
        let catalog = std::mem::take(&mut folder.catalog);
        let blob_index = std::mem::take(&mut folder.blob_index);
        let blob_meta_index = std::mem::take(&mut folder.blob_meta_index);
        let index_records = std::mem::take(&mut folder.index_records);
        let described = std::mem::take(&mut folder.described);
        let blob_events = std::mem::take(&mut folder.blob_events);
        let rebound_reifiers = std::mem::take(&mut folder.rebound_reifiers);
        let reifier_index = std::mem::take(&mut folder.reifier_index);
        self.provenance = std::mem::take(&mut folder.provenance);
        let dictionary_failure = folder.dictionary_failure.take();
        drop(folder);
        if let Some(terms) = external_terms.as_ref() {
            self.external_term_count = terms.count.get();
        }
        self.catalog = catalog;
        self.blob_index = blob_index;
        self.blob_meta_index = blob_meta_index;
        self.index_records = index_records;
        self.described = described;
        self.blob_events = blob_events;
        self.rebound_reifiers = rebound_reifiers;
        self.reifier_index = reifier_index;
        if let Some(error) = dictionary_failure {
            return Err(ProcessError::Dictionary(error));
        }
        if !sink.continue_reading() {
            return Ok(());
        }
        if let Some(terms) = external_terms.as_ref() {
            terms
                .storage
                .borrow_mut()
                .reader_metadata(crate::dictionary::ReaderMetadata {
                    entries: self.retained_entries(),
                    frame_ids: self.frame_ids.len(),
                    frame_capacity: self.frame_ids.capacity(),
                    provenance_subjects: self.provenance.retained_entries(),
                    provenance_capacity: self.provenance.retained_capacity(),
                })?;
        }
        Ok(())
    }

    fn finish_into_result(
        mut self,
        result: &mut StreamingReadResult,
        sink: &mut dyn StreamingSink,
        dictionary: Option<&mut dyn TermStorage>,
    ) -> Result<(), DictionaryError> {
        let external_terms = dictionary
            .map(|storage| {
                Ok::<_, DictionaryError>(ExternalTerms {
                    limits: storage.limits()?,
                    storage: std::cell::RefCell::new(storage),
                    segment: self.segment_index,
                    count: std::cell::Cell::new(self.external_term_count),
                })
            })
            .transpose()?;
        if let Some(terms) = external_terms.as_ref() {
            // Reserve final head/profile/layout slots and at most one native
            // diagnostic per retained index/blob-layout observation, plus the
            // fixed header/footer checks, before running final validation.
            let required = self
                .retained_entries()
                .saturating_add(self.index_records.len())
                .saturating_add(self.blob_events.len())
                .saturating_add(8);
            check_metadata_limit(required, terms.limits)?;
        }
        if self.valid_header {
            // Every frame of this segment has been folded, so a multi-bound
            // reifier id can now be judged against the segment's full term
            // table (see `Folder::report_ambiguous_reifiers`).
            if !self.rebound_reifiers.is_empty() {
                let mut folder = Folder {
                    g: &mut self.g,
                    shared_terms: Some(&mut self.shared_terms),
                    stored_terms: external_terms
                        .as_ref()
                        .map(|terms| terms as &dyn StoredTerms),
                    dictionary_failure: None,
                    sink: Some(sink),
                    content_key: None,
                    segment_index: self.segment_index,
                    materialize: false,
                    streamable: map_get(&self.header, "layout").and_then(Value::as_text)
                        == Some("streamable"),
                    provenance: std::mem::take(&mut self.provenance),
                    catalog: FastMap::default(),
                    blob_index: std::mem::take(&mut self.blob_index),
                    blob_meta_index: std::mem::take(&mut self.blob_meta_index),
                    index_records: Vec::new(),
                    described: FastSet::default(),
                    blob_events: Vec::new(),
                    rebound_reifiers: std::mem::take(&mut self.rebound_reifiers),
                    reifier_index: std::mem::take(&mut self.reifier_index),
                };
                folder.report_ambiguous_reifiers()?;
                if !folder.sink_accepting() {
                    return Ok(());
                }
            }
            self.g.segment_heads.push(self.expected_prev);
            if let Some(head) = self.g.segment_heads.last() {
                sink.segment_head(self.segment_index, head);
                if !sink.continue_reading() {
                    return Ok(());
                }
            }
            let seg_meta = std::mem::take(&mut self.g.meta);
            self.g.segment_meta.push(seg_meta);
            self.g
                .segment_profiles
                .push(text_or(map_get(&self.header, "prof"), "generic").to_string());
            let mut sink_slot = Some(sink);
            check_index_mmr(
                &mut self.g,
                &self.index_records,
                &self.frame_ids,
                self.index_offset,
                &mut sink_slot,
            );
            if sink_slot
                .as_deref()
                .is_some_and(|sink| !sink.continue_reading())
            {
                return Ok(());
            }
            let info = layout_check(
                &mut self.g,
                &self.header,
                &self.index_records,
                &self.blob_events,
                &self.frame_ids,
                self.index_offset,
                &mut sink_slot,
            );
            if sink_slot
                .as_deref()
                .is_some_and(|sink| !sink.continue_reading())
            {
                return Ok(());
            }
            self.g.segment_streamable.push(info);
            if let Some(sink) = sink_slot
                && let Some(info) = self.g.segment_streamable.last()
            {
                sink.streamable_layout(self.segment_index, info);
                if !sink.continue_reading() {
                    return Ok(());
                }
            }
        }
        absorb_segment_result(result, &mut self.g);
        Ok(())
    }
}

fn header_retained_entries(header: &[(Value, Value)]) -> usize {
    let nested = ["cat", "dct"]
        .into_iter()
        .filter_map(|key| match map_get(header, key) {
            Some(Value::Map(entries)) => Some(entries.len()),
            _ => None,
        })
        .fold(0usize, usize::saturating_add);
    header.len().saturating_add(nested)
}

/// Read a GTS CBOR Sequence from a byte stream into a [`StreamingSink`].
///
/// This additive API consumes one CBOR item at a time and returns only reader
/// sidecar state. It keeps the segment-local term table and validation
/// sidecars needed for correct diagnostics, but it does not materialize the
/// final graph union, folded quads, suppressions, annotations, opaque rows,
/// signatures, or blob payloads.
pub fn read_to_sink_from_reader<R: Read>(
    reader: R,
    options: ReadOptions<'_>,
    sink: &mut dyn StreamingSink,
) -> StreamingReadResult {
    let input_maximum = sink
        .encoded_input_limit()
        .map(|limit| u64::try_from(limit).unwrap_or(u64::MAX));
    let mut reader = StreamingCountingReader {
        inner: reader,
        pos: 0,
        clean_eof: false,
        address_exhausted: None,
        maximum: sink.encoded_frame_limit(),
        input_maximum,
    };
    read_items(&mut reader, options, sink)
}

/// Drive a byte stream under one whole-read resource contract.
///
/// Every sink callback, including diagnostics, is provisional until this
/// function returns `Ok`; callers must discard them on refusal. `Ok` confirms
/// resource admission, not log completeness: inspect the returned diagnostics
/// and reject a torn log or expected-head mismatch before committing events.
/// The active segment is never finalized after a limit trips.
///
/// # Errors
/// Returns the first typed whole-read resource refusal.
pub fn read_to_sink_from_reader_with_limits<R: Read>(
    reader: R,
    options: ReadOptions<'_>,
    limits: GtsReadLimits,
    sink: &mut dyn StreamingSink,
) -> Result<(StreamingReadResult, GtsReadUsage), GtsReadLimitError> {
    let limits = limits_for_sink(limits, sink);
    let input_maximum = u64::try_from(limits.encoded_input_bytes).unwrap_or(u64::MAX);
    let mut reader = StreamingCountingReader {
        inner: reader,
        pos: 0,
        clean_eof: false,
        address_exhausted: None,
        maximum: Some(limits.encoded_frame_bytes),
        input_maximum: Some(input_maximum),
    };
    let mut limiter = read_limits::ReadLimiter::new(sink, limits, 0);
    let mut result = read_items(&mut reader, options, &mut limiter);
    let tail = finish_bounded_input(&mut reader, &mut limiter, result.torn.is_none());
    let follows_torn_item = tail.torn.is_some();
    if let Some(error) = tail.torn {
        let offset = error.offset;
        push_bounded_tail_diagnostic(&mut result, &mut limiter, offset, error);
    }
    if let Some(cause) = tail.drain {
        let offset = reader.pos;
        if limiter.continue_reading() {
            push_bounded_tail_drain_diagnostic(
                &mut result,
                Some(&mut limiter),
                offset,
                cause,
                follows_torn_item,
            );
        } else {
            limiter.account_diagnostic();
            push_bounded_tail_drain_diagnostic(&mut result, None, offset, cause, follows_torn_item);
        }
    }
    limiter.complete_input(usize::try_from(reader.pos).unwrap_or(usize::MAX));
    let usage = limiter.usage();
    let error = limiter.take_error();
    if let Some(error) = error {
        result.diagnostics.push(error.diagnostic());
        Err(error)
    } else {
        Ok((result, usage))
    }
}

/// Read a byte stream through the same caller-owned dictionary fold.
///
/// This has the ownership and resource boundaries of
/// [`read_to_sink_with_dictionary`] while consuming source items incrementally.
///
/// # Errors
/// Returns original dictionary storage, admission and cancellation failures.
pub fn read_to_sink_from_reader_with_dictionary<R: Read>(
    reader: R,
    options: ReadOptions<'_>,
    dictionary: &mut dyn TermStorage,
    sink: &mut dyn StreamingSink,
) -> Result<StreamingReadResult, DictionaryError> {
    let limits = dictionary.limits()?;
    let input_maximum = sink
        .encoded_input_limit()
        .map(|limit| u64::try_from(limit).unwrap_or(u64::MAX));
    let mut reader = StreamingCountingReader {
        inner: reader,
        pos: 0,
        clean_eof: false,
        address_exhausted: None,
        maximum: Some(
            limits
                .encoded_frame_bytes
                .min(sink.encoded_frame_limit().unwrap_or(usize::MAX)),
        ),
        input_maximum,
    };
    read_items_stored(&mut reader, options, sink, Some(dictionary), true)
}

/// Drive a byte stream through caller-owned dictionary storage under a
/// whole-read resource contract.
///
/// Sink and storage events are provisional until this function returns `Ok`
/// and the returned diagnostics confirm the complete log was accepted. `Ok`
/// confirms resource admission, not log completeness: callers must discard or
/// roll back events for a torn log or expected-head mismatch. Dictionary
/// storage is not committed after a whole-read limit trips.
///
/// # Errors
/// Returns the first whole-read refusal as a dictionary limit, followed by the
/// original dictionary storage, admission and cancellation failures.
pub fn read_to_sink_from_reader_with_dictionary_and_limits<R: Read>(
    reader: R,
    options: ReadOptions<'_>,
    read_limits: GtsReadLimits,
    dictionary: &mut dyn TermStorage,
    sink: &mut dyn StreamingSink,
) -> Result<StreamingReadResult, DictionaryError> {
    let dictionary_limits = dictionary.limits()?;
    let mut read_limits = limits_for_sink(read_limits, sink);
    read_limits.encoded_frame_bytes = read_limits
        .encoded_frame_bytes
        .min(dictionary_limits.encoded_frame_bytes);
    let input_maximum = u64::try_from(read_limits.encoded_input_bytes).unwrap_or(u64::MAX);
    let mut reader = StreamingCountingReader {
        inner: reader,
        pos: 0,
        clean_eof: false,
        address_exhausted: None,
        maximum: Some(read_limits.encoded_frame_bytes),
        input_maximum: Some(input_maximum),
    };
    let mut limiter = read_limits::ReadLimiter::new(sink, read_limits, 0);
    let result = read_items_stored(&mut reader, options, &mut limiter, Some(dictionary), false)?;
    let tail = finish_bounded_input(&mut reader, &mut limiter, result.torn.is_none());
    limiter.complete_input(usize::try_from(reader.pos).unwrap_or(usize::MAX));
    if let Some(error) = limiter.take_error() {
        return Err(dictionary_read_limit(&error));
    }
    match (tail.torn, tail.drain) {
        (Some(torn), Some(drain)) => {
            return Err(DictionaryError::Tail {
                torn: Box::new(torn),
                drain,
            });
        }
        (Some(error), None) => return Err(DictionaryError::Replay(error.cause)),
        (None, Some(cause)) => return Err(DictionaryError::Io(cause)),
        (None, None) => {}
    }
    if limiter.continue_reading() && result_allows_storage_commit(&result) {
        dictionary.commit()?;
    }
    Ok(result)
}

fn read_items(
    reader: &mut impl ItemSource,
    options: ReadOptions<'_>,
    sink: &mut dyn StreamingSink,
) -> StreamingReadResult {
    // Resident adapters perform no fallible dictionary-storage operation.
    match read_items_stored(reader, options, sink, None, false) {
        Ok(result) => result,
        Err(error) => unreachable!("resident dictionary storage cannot fail: {error}"),
    }
}

fn read_items_stored(
    reader: &mut impl ItemSource,
    options: ReadOptions<'_>,
    sink: &mut dyn StreamingSink,
    mut dictionary: Option<&mut dyn TermStorage>,
    commit_storage: bool,
) -> Result<StreamingReadResult, DictionaryError> {
    let stored = dictionary.is_some();
    let limits = dictionary
        .as_deref_mut()
        .map(TermStorage::limits)
        .transpose()?;
    let mut cancelled = false;
    let result = (|| {
        let mut result = StreamingReadResult::default();
        let mut completed_meta_entries = 0usize;
        let mut torn_cause = None;
        let mut item_index = 0u64;
        let mut current: Option<ActiveStreamingSegment> = None;
        loop {
            let (item, frame_start, frame_end) = match reader.next() {
                Ok(Some(item)) => item,
                Ok(None) => break,
                Err(ItemError::Dictionary(
                    error @ DictionaryError::Limit {
                        resource: "encoded-input-bytes",
                        required,
                        limit,
                    },
                )) => {
                    sink.encoded_input_refused(required, limit);
                    if !sink.continue_reading() {
                        cancelled = true;
                        return Ok(result);
                    }
                    if !stored {
                        cancelled = true;
                        return Ok(result);
                    }
                    return Err(error);
                }
                Err(ItemError::Dictionary(error)) => return Err(error),
                Err(ItemError::Limit { required, limit }) => {
                    sink.encoded_frame_refused(required, limit);
                    if !sink.continue_reading() {
                        cancelled = true;
                        return Ok(result);
                    }
                    if !stored {
                        cancelled = true;
                        return Ok(result);
                    }
                    return Err(DictionaryError::Limit {
                        resource: "encoded-frame-bytes",
                        required,
                        limit,
                    });
                }
                Err(ItemError::Torn(torn)) => {
                    if stored && torn.cause.allocation_cause().is_some() {
                        return Err(DictionaryError::Replay(torn.cause));
                    }
                    if let Some((position, read)) = reader.address_exhausted() {
                        push_result_diagnostic(
                            &mut result,
                            sink,
                            Diagnostic {
                                cause: None,
                                code: "ResourceLimit".to_owned(),
                                detail: "GTS source byte offset exceeds u64::MAX".to_owned(),
                                frame_index: Some(item_index),
                            }
                            .with_native_cause(FoldError::ByteOffset { position, read }),
                        );
                        return Ok(result);
                    }
                    result.torn = Some(torn.offset);
                    torn_cause = Some(torn);
                    break;
                }
            };
            let encoded_bytes =
                usize::try_from(frame_end.saturating_sub(frame_start)).unwrap_or(usize::MAX);
            sink.item(encoded_bytes);
            if !sink.continue_reading() {
                cancelled = true;
                return Ok(result);
            }
            if let StreamItem::Header(item) = item {
                if let Some(segment) = current.take() {
                    if !options.allow_segments {
                        segment.finish_into_result(
                            &mut result,
                            sink,
                            dictionary
                                .as_mut()
                                .map(|store| &mut **store as &mut dyn TermStorage),
                        )?;
                        if !sink.continue_reading() {
                            cancelled = true;
                            return Ok(result);
                        }
                        push_result_diagnostic(
                            &mut result,
                            sink,
                            Diagnostic {
                                cause: None,
                                code: "SegmentBoundary".to_string(),
                                detail: format!(
                                    "segment boundary at item {item_index} but reader is in \
                                     pre-segment mode; remainder of file NOT folded (folding \
                                     it with file-global term-ids would silently misfold — §16)"
                                ),
                                frame_index: Some(item_index),
                            }
                            .with_native_cause(FoldError::SegmentBoundary { item: item_index }),
                        );
                        if !sink.continue_reading() {
                            cancelled = true;
                            return Ok(result);
                        }
                        let required = retained_result_entries(
                            &result,
                            result
                                .segment_meta
                                .iter()
                                .map(Vec::len)
                                .fold(0usize, usize::saturating_add),
                        );
                        sink.retained_metadata(required);
                        if !sink.continue_reading() {
                            cancelled = true;
                        }
                        return Ok(result);
                    }
                    segment.finish_into_result(
                        &mut result,
                        sink,
                        dictionary
                            .as_mut()
                            .map(|store| &mut **store as &mut dyn TermStorage),
                    )?;
                    if !sink.continue_reading() {
                        cancelled = true;
                        return Ok(result);
                    }
                    completed_meta_entries = completed_meta_entries
                        .saturating_add(result.segment_meta.last().map_or(0, Vec::len));
                } else if item_index != 0 {
                    push_result_diagnostic(
                        &mut result,
                        sink,
                        Diagnostic {
                            cause: None,
                            code: "DamagedFrame".to_string(),
                            detail: "first item is not a header".to_string(),
                            frame_index: Some(0),
                        }
                        .with_native_cause(FoldError::FirstHeader),
                    );
                    return Ok(result);
                }
                let completed_retained = retained_result_entries(&result, completed_meta_entries);
                sink.retained_metadata(completed_retained);
                if !sink.continue_reading() {
                    cancelled = true;
                    return Ok(result);
                }
                let retained_header_entries =
                    unwrap_header(&item).map_or(1, |header| header_retained_entries(header));
                sink.metadata_entries(retained_header_entries);
                if !sink.continue_reading() {
                    cancelled = true;
                    return Ok(result);
                }
                current = Some(ActiveStreamingSegment::new(
                    item,
                    item_index,
                    result.segment_heads.len() as u64,
                    sink,
                ));
            } else if let Some(segment) = current.as_mut() {
                let StreamItem::Frame(item) = item else {
                    unreachable!("headers are handled before frame dispatch");
                };
                if let Err(error) = segment.process_frame(
                    item.view(),
                    item_index,
                    ByteRange {
                        start: frame_start,
                        end: frame_end,
                    },
                    sink,
                    options.content_key,
                    dictionary
                        .as_mut()
                        .map(|store| &mut **store as &mut dyn TermStorage),
                ) {
                    let cause = match error {
                        ProcessError::Dictionary(error) => return Err(error),
                        ProcessError::Decode(cause)
                            if stored && cause.allocation_cause().is_some() =>
                        {
                            return Err(DictionaryError::Replay(cause));
                        }
                        ProcessError::Decode(cause) => cause,
                    };
                    result.torn = Some(frame_start);
                    torn_cause = Some(TornAppendError {
                        offset: frame_start,
                        cause,
                    });
                    break;
                }
            } else {
                push_result_diagnostic(
                    &mut result,
                    sink,
                    Diagnostic {
                        cause: None,
                        code: "DamagedFrame".to_string(),
                        detail: "first item is not a header".to_string(),
                        frame_index: Some(0),
                    }
                    .with_native_cause(FoldError::FirstHeader),
                );
                return Ok(result);
            }
            if !sink.continue_reading() {
                cancelled = true;
                return Ok(result);
            }
            let required = completed_meta_entries
                .saturating_add(result.diagnostics.len())
                .saturating_add(result.segment_heads.len().saturating_mul(4))
                .saturating_add(
                    current
                        .as_ref()
                        .map_or(0, ActiveStreamingSegment::retained_entries),
                );
            sink.retained_metadata(required);
            if !sink.continue_reading() {
                cancelled = true;
                return Ok(result);
            }
            if let Some(limits) = limits {
                check_metadata_limit(required, limits)?;
            }
            item_index = match item_index.checked_add(1) {
                Some(next) => next,
                None => {
                    push_result_diagnostic(
                        &mut result,
                        sink,
                        Diagnostic {
                            cause: None,
                            code: "ResourceLimit".to_owned(),
                            detail: "GTS item ordinal exceeds u64::MAX".to_owned(),
                            frame_index: Some(item_index),
                        }
                        .with_native_cause(FoldError::ItemOrdinal { item: item_index }),
                    );
                    return Ok(result);
                }
            };
        }

        if item_index == 0 {
            let diagnostic = Diagnostic {
                cause: None,
                code: "EmptyFile".to_string(),
                detail: "no CBOR items".to_string(),
                frame_index: None,
            };
            push_result_diagnostic(
                &mut result,
                sink,
                match torn_cause {
                    Some(error) => diagnostic.with_native_cause(error),
                    None => diagnostic.with_native_cause(FoldError::EmptyFile),
                },
            );
            return Ok(result);
        }
        if !sink.continue_reading() {
            cancelled = true;
            return Ok(result);
        }
        if let Some(segment) = current {
            segment.finish_into_result(
                &mut result,
                sink,
                dictionary
                    .as_mut()
                    .map(|store| &mut **store as &mut dyn TermStorage),
            )?;
            if !sink.continue_reading() {
                cancelled = true;
                return Ok(result);
            }
        }

        if let Some(expected) = options.expected_head {
            let last_head = result.segment_heads.last().cloned().unwrap_or_default();
            if last_head != expected {
                push_result_diagnostic(
                    &mut result,
                    sink,
                    Diagnostic {
                        cause: None,
                        code: "TruncatedLog".to_string(),
                        detail: "observed head does not match expected head".to_string(),
                        frame_index: None,
                    }
                    .with_native_cause(FoldError::ExpectedHead {
                        actual: last_head,
                        expected: expected.to_vec(),
                    }),
                );
                if !sink.continue_reading() {
                    cancelled = true;
                    return Ok(result);
                }
            }
        }
        if let Some(error) = torn_cause {
            push_result_diagnostic(
                &mut result,
                sink,
                Diagnostic {
                    cause: None,
                    code: "TornAppendError".to_string(),
                    detail: error.to_string(),
                    frame_index: None,
                }
                .with_native_cause(error),
            );
            if !sink.continue_reading() {
                cancelled = true;
                return Ok(result);
            }
        }
        let required = retained_result_entries(
            &result,
            result
                .segment_meta
                .iter()
                .map(Vec::len)
                .fold(0usize, usize::saturating_add),
        );
        sink.retained_metadata(required);
        if !sink.continue_reading() {
            cancelled = true;
            return Ok(result);
        }
        Ok(result)
    })();
    if result.is_ok() && !cancelled && sink.continue_reading() {
        if let (Some(limits), Ok(result)) = (limits, &result) {
            let required = retained_result_entries(
                result,
                result
                    .segment_meta
                    .iter()
                    .map(Vec::len)
                    .fold(0usize, usize::saturating_add),
            );
            check_metadata_limit(required, limits)?;
        }
        if commit_storage && let Some(storage) = dictionary {
            storage.commit()?;
        }
    }
    result
}

fn retained_result_entries(result: &StreamingReadResult, segment_meta_entries: usize) -> usize {
    segment_meta_entries
        .saturating_add(result.diagnostics.len())
        .saturating_add(result.segment_heads.len().saturating_mul(4))
}

fn check_metadata_limit(required: usize, limits: DictionaryLimits) -> Result<(), DictionaryError> {
    if required > limits.metadata_entries {
        return Err(DictionaryError::Limit {
            resource: "retained-metadata-entries",
            required,
            limit: limits.metadata_entries,
        });
    }
    Ok(())
}

/// The per-segment view of a file — the input to composition tooling (§14.1):
/// each segment folded independently, plus the file-level torn marker and any
/// fatal pre-segmentation diagnostic.
#[derive(Debug)]
pub struct FileSegments {
    /// One fold per segment, in file order, each carrying its OWN diagnostics.
    pub segments: Vec<Graph>,
    /// Original refusal at a torn trailing item (§3), if any.
    pub torn: Option<TornAppendError>,
    /// Set when the file never reaches segmentation (empty, or the first item
    /// is not a header) — `segments` is empty in that case.
    pub fatal: Option<Diagnostic>,
}

/// Fold a file segment-by-segment WITHOUT unioning — the composition ledger
/// view that `gts info`/`gts verify` report per-segment (§14.1).
pub fn read_file_segments(data: &[u8]) -> FileSegments {
    read_file_segments_unbounded(data)
}

/// Fold a file segment-by-segment under an explicit whole-read contract.
///
/// # Errors
/// Returns the first resource refusal without publishing partial segments.
pub fn read_file_segments_with_limits(
    data: &[u8],
    limits: GtsReadLimits,
) -> Result<FileSegments, GtsReadLimitError> {
    check_read_limits(data, ReadOptions::new(true, None), limits)?;
    Ok(read_file_segments_unbounded(data))
}

fn read_file_segments_unbounded(data: &[u8]) -> FileSegments {
    let (items, torn) = iter_items_with_error(data);
    if items.is_empty() {
        let diagnostic = Diagnostic {
            cause: None,
            code: "EmptyFile".to_string(),
            detail: "no CBOR items".to_string(),
            frame_index: None,
        };
        let diagnostic = match &torn {
            Some(error) => diagnostic.with_native_cause(error.clone()),
            None => diagnostic.with_native_cause(FoldError::EmptyFile),
        };
        return FileSegments {
            segments: Vec::new(),
            torn,
            fatal: Some(diagnostic),
        };
    }
    let bounds: Vec<usize> = items
        .iter()
        .enumerate()
        .filter(|(_, (_, item))| is_header_item(item))
        .map(|(i, _)| i)
        .collect();
    if bounds.first() != Some(&0) {
        return FileSegments {
            segments: Vec::new(),
            torn,
            fatal: Some(
                Diagnostic {
                    cause: None,
                    code: "DamagedFrame".to_string(),
                    detail: "first item is not a header".to_string(),
                    frame_index: Some(0),
                }
                .with_native_cause(FoldError::FirstHeader),
            ),
        };
    }
    let ends = bounds.iter().skip(1).copied().chain([items.len()]);
    let ranges: Vec<(usize, usize)> = bounds.iter().copied().zip(ends).collect();
    let segments = fold_segments(&items, &ranges, None);
    FileSegments {
        segments,
        torn,
        fatal: None,
    }
}

/// Fold each `(start, end)` segment range independently, in file order.
///
/// Segments have independent integrity (§3.1): each carries its own genesis,
/// id/prev chain, signatures, and index, so cross-segment verification is
/// embarrassingly parallel. Folds run on the pool when no content-key resolver is
/// supplied (the resolver closure is not required to be thread-safe); results
/// are collected by segment position, so the folded graphs — and every
/// diagnostic they carry — are identical to a sequential fold regardless of
/// scheduling. On targets without threads the pool executes inline.
fn fold_segments(
    items: &[(usize, Value)],
    ranges: &[(usize, usize)],
    content_key: Option<&ContentKeyResolver<'_>>,
) -> Vec<Graph> {
    if content_key.is_none() && ranges.len() > 1 {
        purrdf_par::map(ranges, |&(a, b)| read_segment(&items[a..b], a as u64, None))
    } else {
        ranges
            .iter()
            .map(|&(a, b)| read_segment(&items[a..b], a as u64, content_key))
            .collect()
    }
}

/// Recompute every frame's BLAKE3 content id concurrently (§9.1).
///
/// Each frame's `"id"` hashes a self-contained byte range, so all frame
/// hashes are recomputed in parallel and the fold that follows reduces to a
/// trivial sequential `"prev"`-equality pass — no accumulating dependency
/// forces single-threaded verification. Ids are collected by frame position
/// (never thread completion order), keeping every downstream diagnostic in
/// exact frame order. Non-map items yield `None`; the fold reports their
/// diagnostics itself.
fn parallel_content_ids(items: &[(usize, Value)]) -> Vec<Option<Vec<u8>>> {
    purrdf_par::map(items, |(_, raw)| match raw {
        Value::Map(frame) => Some(content_id(frame)),
        _ => None,
    })
}

fn read_segment(
    items: &[(usize, Value)],
    index_offset: u64,
    content_key: Option<&ContentKeyResolver<'_>>,
) -> Graph {
    let mut g = Graph::default();
    let mut sink = None;
    let (_, raw_header) = &items[0];
    let header = match unwrap_header(raw_header) {
        Ok(h) => h,
        Err(e) => {
            push_diagnostic(
                &mut g,
                &mut sink,
                Diagnostic {
                    cause: None,
                    code: "DamagedFrame".to_string(),
                    detail: format!("invalid header: {e}"),
                    frame_index: Some(index_offset),
                }
                .with_native_cause(e),
            );
            return g;
        }
    };
    let stored_hid: Option<Vec<u8>> = match map_get(header, "id") {
        Some(Value::Bytes(b)) => Some(b.clone()),
        _ => None,
    };
    if stored_hid.as_deref() != Some(&header_id(header)[..]) {
        push_diagnostic(
            &mut g,
            &mut sink,
            Diagnostic {
                cause: None,
                code: "DamagedFrame".to_string(),
                detail: "header self-hash mismatch".to_string(),
                frame_index: Some(index_offset),
            }
            .with_native_cause(FoldError::HeaderHash {
                stored: stored_hid.clone(),
                computed: header_id(header),
            }),
        );
    }
    if map_get(header, "gts").and_then(Value::as_text) != Some(MAGIC)
        || map_get(header, "v").and_then(as_i128) != Some(i128::from(VERSION))
    {
        push_diagnostic(
            &mut g,
            &mut sink,
            Diagnostic {
                cause: None,
                code: "DamagedFrame".to_string(),
                detail: format!(
                    "unsupported header magic/version {:?}/{:?}",
                    map_get(header, "gts"),
                    map_get(header, "v")
                ),
                frame_index: Some(index_offset),
            }
            .with_native_cause(FoldError::HeaderVersion {
                magic: map_get(header, "gts").cloned(),
                version: map_get(header, "v").cloned(),
            }),
        );
    }
    let mut expected_prev: Vec<u8> = stored_hid.unwrap_or_default();
    // per-frame chain ids, by 0-based frame position
    let mut frame_ids: Vec<Vec<u8>> = Vec::new();

    // §9.1 parallel verification: hash every frame's content id up front,
    // concurrently; the fold below then walks the chain sequentially with a
    // cheap `prev`-equality check per frame.
    let mut computed_ids = parallel_content_ids(&items[1..]);

    let (index_records, blob_events) = {
        let catalog = catalog_from(header);
        let mut folder = Folder {
            g: &mut g,
            shared_terms: None,
            stored_terms: None,
            dictionary_failure: None,
            sink: None,
            content_key,
            segment_index: 0,
            materialize: true,
            streamable: map_get(header, "layout").and_then(Value::as_text) == Some("streamable"),
            provenance: crate::compact::ProvenanceSubjects::default(),
            catalog,
            blob_index: DigestIndex::default(),
            blob_meta_index: DigestIndex::default(),
            index_records: Vec::new(),
            described: FastSet::default(),
            blob_events: Vec::new(),
            rebound_reifiers: Vec::new(),
            reifier_index: ReifierIndex::default(),
        };
        for (index, (_, raw)) in items[1..].iter().enumerate() {
            let abs_index = (index as u64)
                .checked_add(1)
                .and_then(|index| index.checked_add(index_offset))
                .expect("bounded file item count fits u64");
            let Value::Map(frame) = raw else {
                folder.diag(FoldError::FrameMap, abs_index);
                frame_ids.push(Vec::new());
                continue;
            };
            let stored_id: Option<&Vec<u8>> = match map_get(frame, "id") {
                Some(Value::Bytes(b)) => Some(b),
                _ => None,
            };
            let computed = computed_ids[index]
                .take()
                .unwrap_or_else(|| content_id(frame));
            if stored_id.map(|b| &b[..]) != Some(&computed[..]) {
                folder.diag(
                    FoldError::SelfHash {
                        stored: stored_id.cloned(),
                        computed: computed.clone(),
                    },
                    abs_index,
                );
                let ftype = text_or(map_get(frame, "t"), "").to_string();
                folder.opaque(frame, &ftype, "damaged");
                expected_prev = stored_id.cloned().unwrap_or(computed);
                frame_ids.push(expected_prev.clone());
                continue;
            }
            let prev_ok = matches!(map_get(frame, "prev"),
                Some(Value::Bytes(b)) if *b == expected_prev);
            if !prev_ok {
                folder.diag(
                    FoldError::Previous {
                        actual: map_get(frame, "prev")
                            .and_then(Value::as_bytes)
                            .map(<[u8]>::to_vec),
                        expected: expected_prev.clone(),
                    },
                    abs_index,
                );
            }
            expected_prev.clone_from(&computed);
            frame_ids.push(expected_prev.clone());
            if let Some(sig) = map_get(frame, "sig") {
                // No key provider in this baseline — a well-formed signature
                // is recorded as "unverified" with its raw COSE bytes retained
                // (compaction carries it detached, §10.1); a malformed one is
                // recorded as "invalid", never silently dropped.
                let (status, cose) = match sig {
                    Value::Bytes(b) => ("unverified", Some(b.clone())),
                    _ => ("invalid", None),
                };
                folder.push_signature(Signature {
                    frame_id: computed.clone(),
                    kid: None,
                    status: status.to_string(),
                    cose,
                    packaging: crate::compact::packaging_role(
                        &folder.provenance,
                        text_or(map_get(frame, "t"), ""),
                        folder.streamable,
                    ),
                });
            }
            folder.fold_frame(frame, abs_index, map_get(frame, "d").map(ValueRef::Owned));
        }
        // Resident lookup has no fallible external storage operation.
        folder
            .report_ambiguous_reifiers()
            .expect("resident term lookup cannot fail");
        (folder.index_records, folder.blob_events)
    };
    g.segment_heads.push(expected_prev);
    let seg_meta = g.meta.clone();
    g.segment_meta.push(seg_meta);
    g.segment_profiles
        .push(text_or(map_get(header, "prof"), "generic").to_string());
    check_index_mmr(&mut g, &index_records, &frame_ids, index_offset, &mut sink);
    let info = layout_check(
        &mut g,
        header,
        &index_records,
        &blob_events,
        &frame_ids,
        index_offset,
        &mut sink,
    );
    g.segment_streamable.push(info);
    g
}

#[cfg(test)]
mod transformed_payload_tests {
    use purrdf_lex::cbor::Value;

    use super::read;
    use crate::wire::canonical;
    use crate::writer::Writer;

    #[test]
    fn streaming_offsets_cross_u32_and_refuse_terminal_overflow() {
        use super::{StreamingCountingReader, next_stream_item};
        let mut reader = StreamingCountingReader {
            inner: std::io::Cursor::new([1u8]),
            pos: (1 << 32) + 7,
            clean_eof: false,
            address_exhausted: None,
            maximum: None,
            input_maximum: None,
        };
        let (_, start, end) = next_stream_item(&mut reader).unwrap().unwrap();
        assert_eq!(start, (1 << 32) + 7);
        assert_eq!(end, (1 << 32) + 8);
        let mut reader = StreamingCountingReader {
            inner: std::io::Cursor::new([1u8]),
            pos: u64::MAX,
            clean_eof: false,
            address_exhausted: None,
            maximum: None,
            input_maximum: None,
        };
        assert_eq!(next_stream_item(&mut reader).unwrap_err().offset, u64::MAX);
        assert_eq!(reader.address_exhausted, Some((u64::MAX, 1)));
        assert_eq!(reader.pos, u64::MAX);
    }

    #[test]
    fn global_frame_range_refuses_addresses_outside_the_local_buffer() {
        let context = super::FrameContext {
            segment_index: 1 << 32,
            frame_index: 1 << 32,
            content_id: &[],
            range: super::ByteRange {
                start: (1 << 32) + 1,
                end: (1 << 32) + 2,
            },
            frame_type: "terms",
            valid: false,
        };
        assert!(!context.verify(&[1]));
        assert_eq!(context.range.len(), 1);
    }

    /// A file whose one `terms` frame carries `bytes` through the `gzip`
    /// transform, so the reader decodes them as the frame's payload item.
    fn gzip_terms_file(bytes: Vec<u8>) -> Vec<u8> {
        let mut writer = Writer::new("purrdf.gts");
        writer.add_frame(
            "terms",
            None,
            Some(bytes),
            Some(&["gzip".to_string()]),
            None,
        );
        writer.into_bytes()
    }

    fn one_iri_payload() -> Vec<u8> {
        canonical(&Value::Array(vec![Value::Map(vec![
            (Value::from("k"), Value::from(0_u8)),
            (Value::from("v"), Value::from("https://example.org/s")),
        ])]))
    }

    #[test]
    fn a_transformed_payload_that_is_exactly_one_item_folds() {
        let graph = read(&gzip_terms_file(one_iri_payload()), false, None);
        assert_eq!(graph.diagnostics, Vec::new());
        assert_eq!(graph.terms.len(), 1);
        assert_eq!(
            graph.terms[0].value.as_deref(),
            Some("https://example.org/s")
        );
    }

    #[test]
    fn bytes_after_a_transformed_payload_item_damage_the_frame() {
        let mut bytes = one_iri_payload();
        bytes.push(0x00);
        let graph = read(&gzip_terms_file(bytes), false, None);
        assert_eq!(graph.terms, Vec::new());
        assert!(
            graph
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "DamagedFrame"),
            "{:?}",
            graph.diagnostics
        );
    }
}
