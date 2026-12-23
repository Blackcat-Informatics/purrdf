// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The on-disk pack container: frames
//! [`super::dict`]/[`super::triples`]/[`super::side`]'s independently
//! serialized byte blocks into ONE fixed-layout, mmap-friendly file, written
//! deterministically by [`PackBuilder`] and opened zero-copy by [`PackView`].
//!
//! # On-disk layout
//!
//! Every multi-byte integer is little-endian; there is no pointer-patching —
//! every offset is an absolute byte offset from the start of the file, and
//! every raw section body starts on an 8-byte boundary (so a caller may `mmap`
//! the file and hand a section slice straight to an aligned reader without a
//! copy, even though this codec itself never assumes alignment — see
//! [`super::bits`]'s doc comment on alignment-agnostic parsing).
//!
//! ## Header (fixed, `HEADER_LEN` = 64 bytes, offset `0`)
//!
//! | Field           | Type      | Bytes | Offset | Meaning                                            |
//! |-----------------|-----------|-------|--------|-----------------------------------------------------|
//! | `magic`         | `[u8; 8]` | 8     | 0      | `MAGIC` = `b"PURRPCK1"`                            |
//! | `version`       | `u32`     | 4     | 8      | `FORMAT_VERSION` = `2` (reads `1` too)             |
//! | `flags`         | `u32`     | 4     | 12     | capability bitmask — see "Capability flags" below    |
//! | `n_terms`       | `u64`     | 8     | 16     | the dictionary's total unified-id count              |
//! | `section_count` | `u32`     | 4     | 24     | always `SECTION_COUNT` = `3` in this format version |
//! | `reserved`      | `u32`     | 4     | 28     | always `0`; reserved for a future format revision    |
//! | `rdfc_digest`   | `[u8;32]` | 32    | 32     | the dataset's canonical-identity digest (below)      |
//!
//! ## Capability flags (the header's `flags` field)
//!
//! Bit `i` set iff the correspondingly named [`RdfStoreCapabilities`] field is
//! `true`, in field-declaration order: bit 0 `named_graphs`, bit 1
//! `quoted_triples`, bit 2 `reifiers`, bit 3 `annotations`, bit 4
//! `source_locations`, bit 5 `loss_records`, bit 6 `lookaside`. Every other bit
//! is always `0` in this format version. [`PackView::from_bytes`] recomputes
//! capabilities independently (via [`super::side::capabilities`], never by
//! trusting this field) and fails closed with [`PackError::Malformed`] if the
//! stored flags disagree — the field exists for a caller that wants a
//! capability probe without decoding the dictionary/side-tables, not as a
//! trusted source.
//!
//! ## Section directory (fixed, `SECTION_COUNT` × `ENTRY_LEN` = 156 bytes,
//! immediately after the header at offset `HEADER_LEN`)
//!
//! Three fixed-order entries — DICT, then TRIPLES, then SIDE — each:
//!
//! | Field    | Type      | Bytes | Meaning                                          |
//! |----------|-----------|-------|---------------------------------------------------|
//! | `kind`   | `u32`     | 4     | `SECTION_DICT`/`SECTION_TRIPLES`/`SECTION_SIDE` |
//! | `offset` | `u64`     | 8     | absolute file offset of this section's raw bytes  |
//! | `len`    | `u64`     | 8     | this section's raw byte length                    |
//! | `sha256` | `[u8;32]` | 32    | SHA-256 of this section's raw bytes                |
//!
//! ## Section bytes
//!
//! Starting at `(HEADER_LEN + SECTION_COUNT * ENTRY_LEN).next_multiple_of(8)` (offset
//! 224 in this format version), each section's raw bytes — respectively
//! [`super::dict::EncodedDict::to_bytes`], [`super::triples::Triples::to_bytes`],
//! [`super::side::SideTables::to_bytes`] — follow in fixed order, each
//! zero-padded up to the next 8-byte boundary before the next section starts
//! (no padding after the LAST section — the file ends exactly at its end).
//!
//! # Named-graph declarations
//!
//! A named graph the source declares without giving it any row — no base quad, no
//! reifier row, no annotation row — is carried inside the existing sections rather
//! than in a fourth one: its name has a DICT entry like every other term, and the
//! TRIPLES section holds a zero-row partition keyed by that name's unified id (the
//! same empty partition the default graph has always been allowed to be; see
//! [`super::triples`]). Both format versions use the same three sections.
//! The header's `named_graphs` flag is set because a
//! declared named graph is a named graph the pack carries. [`PackView`] lists the graph
//! among [`DatasetView::named_graphs`], and every reconstruction
//! ([`super::certify::dataset_from_view`], [`super::certify::restore_pack`]) declares
//! it again.
//!
//! Compatibility in both directions follows from using the existing grammar:
//!
//! - a pack written before declarations were carried has no zero-row named partition
//!   and opens exactly as it always did;
//! - a pack carrying declarations is decoded by every version-1 reader, an older
//!   release's included: the 3.0.x reader opens it, enumerates the declared graphs and
//!   certifies it, because the frame, every section grammar and every structural check
//!   are the ones it already applies;
//! - a source with no declaration-only graph writes the same sections it wrote
//!   before. A graph that owns only statement-layer rows is not declaration-only: it
//!   gets no partition, and [`PackView`] enumerates it from the side tables.
//!
//! The `rdfc_digest` of version `1` is the SHA-256 of the RDFC-1.0 canonical N-Quads,
//! which has no spelling for an empty graph, so a declaration never changes it there.
//! Version `2` records the digest of the canonical line sequence, which holds one
//! line for each declared empty graph, so a dataset and the same dataset with extra
//! declared empty graphs have different digests. [`super::certify::verify_pack`]
//! certifies both versions, each by the function that recorded its digest. The pack
//! BYTES — the DICT and TRIPLES sections, their directory digests, and therefore any
//! digest of the whole file — also differ, and only for a source that declares a
//! graph with no row.
//!
//! # Determinism
//!
//! [`PackBuilder::build_bytes`] is a pure function of the source's VALUE content
//! (no hash-iteration order, no wall-clock, no RNG reaches the output — see the
//! byte-determinism discipline each of [`super::dict`]/[`super::triples`]/
//! [`super::side`] already upholds and this module inherits by construction):
//! two calls on the same dataset produce byte-identical output.
//!
//! # One encoder, flat or shared
//!
//! [`PackBuilder::build_view_bytes`] writes this same format from any
//! [`crate::FallibleDatasetView`], and [`PackBuilder::build_bytes`] is a
//! DELEGATION to it through the frozen dataset's own view impl. There is no
//! second encoder and no fallback path, so flat/view byte parity is structural:
//! a composite, a delta or a graph selection holding the content a flat dataset
//! holds writes the flat dataset's bytes, because it runs the flat dataset's
//! code. View-local ids never reach the output — every term is resolved to its
//! value and the unified id space is re-derived from canonical value order.
//!
//! # Verification on open
//!
//! [`PackView::from_bytes`] fails closed at every step, in order: magic,
//! version, section count, EACH section's SHA-256 (before the section's bytes
//! are handed to its own reader), each submodule's own internal structural
//! validation ([`super::dict::PackDict::open`]/
//! [`super::triples::TriplesRef::from_bytes`]/
//! [`super::side::SideTablesRef::from_bytes`]), the RDF positions of the
//! referenced terms and the header counts and flags. Canonical identity
//! requires independent verification.

use purrdf_hash::sha2::Sha256;

use crate::bytes::{read_u32_le, read_u64_le};
use crate::dataset_view::{DatasetView, DrainCheckpoint, FallibleDatasetView, checkpointed_drain};
use crate::ir::canon::labelled::try_canonical_digest_view;
use crate::{CanonError, RdfDataset, RdfStoreCapabilities};

use super::dict::{EncodeError, PackDict, PackDictError};
use super::side::{self, PackSideError, SideTables, SideTablesRef};
use super::triples::{PackTriplesError, Triples, TriplesRef};
use super::{PackLimits, limits::Rows};
use purrdf_lex::allocation::{CapacitySpace, StorageError};

// ---------------------------------------------------------------------------
// Fixed layout constants.
// ---------------------------------------------------------------------------

/// The 8-byte magic every pack file starts with. Chosen to be a stable,
/// human-legible ASCII tag (`"PURRPCK1"`) rather than an arbitrary byte
/// pattern, so a hex dump or `file`-style sniff immediately identifies the
/// format; the trailing `1` is NOT the format version (that is the separate
/// `version` header field) — it is fixed for the life of this magic string,
/// bumped only if the magic itself is ever retired.
const MAGIC: [u8; 8] = *b"PURRPCK1";

/// The on-disk format version [`PackBuilder::build_bytes`] writes. Its
/// `rdfc_digest` header field is the digest of the dataset's canonical line
/// sequence ([`crate::CANON_LABELLING_NAME`]).
const FORMAT_VERSION: u32 = 2;

/// The earlier format version [`PackView::from_bytes`] still reads. Its
/// `rdfc_digest` header field is the SHA-256 of the dataset's RDFC-1.0
/// canonical N-Quads ([`crate::rdfc12`]); [`super::certify::verify_pack`]
/// recomputes it with that function. The frame, the sections and every
/// structural check are the same as in [`FORMAT_VERSION`].
const FORMAT_VERSION_RDFC12: u32 = 1;

/// The number of fixed-order sections this format version frames.
const SECTION_COUNT: usize = 3;

/// The directory tag for the [`super::dict`] section.
const SECTION_DICT: u32 = 1;
/// The directory tag for the [`super::triples`] section.
const SECTION_TRIPLES: u32 = 2;
/// The directory tag for the [`super::side`] section.
const SECTION_SIDE: u32 = 3;

/// The fixed-order tags every pack file's directory carries, in the exact
/// on-disk order (DICT, TRIPLES, SIDE).
const SECTION_KINDS: [u32; SECTION_COUNT] = [SECTION_DICT, SECTION_TRIPLES, SECTION_SIDE];

/// The header's total byte length (see the [module docs](self) table).
const HEADER_LEN: usize = 64;

/// One section directory entry's fixed byte length (`kind` + `offset` + `len`
/// + `sha256`).
const ENTRY_LEN: usize = 4 + 8 + 8 + 32;

/// Capability bit positions within the header's `flags` field, in
/// [`RdfStoreCapabilities`]'s field-declaration order.
const FLAG_NAMED_GRAPHS: u32 = 1 << 0;
const FLAG_QUOTED_TRIPLES: u32 = 1 << 1;
const FLAG_REIFIERS: u32 = 1 << 2;
const FLAG_ANNOTATIONS: u32 = 1 << 3;
const FLAG_SOURCE_LOCATIONS: u32 = 1 << 4;
const FLAG_LOSS_RECORDS: u32 = 1 << 5;
const FLAG_LOOKASIDE: u32 = 1 << 6;

/// Encode `caps` as the header's `flags` bitmask — see "Capability flags" in
/// the [module docs](self).
fn capabilities_to_flags(caps: RdfStoreCapabilities) -> u32 {
    let mut flags = 0u32;
    if caps.named_graphs {
        flags |= FLAG_NAMED_GRAPHS;
    }
    if caps.quoted_triples {
        flags |= FLAG_QUOTED_TRIPLES;
    }
    if caps.reifiers {
        flags |= FLAG_REIFIERS;
    }
    if caps.annotations {
        flags |= FLAG_ANNOTATIONS;
    }
    if caps.source_locations {
        flags |= FLAG_SOURCE_LOCATIONS;
    }
    if caps.loss_records {
        flags |= FLAG_LOSS_RECORDS;
    }
    if caps.lookaside {
        flags |= FLAG_LOOKASIDE;
    }
    flags
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Which of [`PackBuilder::build_view_bytes`]'s two operational checkpoints
/// observed a source view's failure.
///
/// The distinction is not cosmetic. A view that faults mid-read STOPS YIELDING
/// rather than erroring, so `BeforeRows` says the view was already broken when
/// the encoder arrived, while `AfterRows` says the row stream this pack would
/// have described was truncated underneath it — a pack framed over that
/// truncation would carry a canonical-identity digest its source never had.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackCheckpoint {
    /// Sampled before a single row was drained.
    BeforeRows,
    /// Sampled after every row was drained and the identity digest taken.
    AfterRows,
}

impl purrdf_hash::error::StructuredError for PackCheckpoint {
    purrdf_hash::error_visit! {
        BeforeRows => "pack-before-rows" {},
        AfterRows => "pack-after-rows" {},
    }
}

impl std::fmt::Display for PackCheckpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::BeforeRows => "before rows",
            Self::AfterRows => "after rows",
        })
    }
}

/// Map the shared, crate-internal [`DrainCheckpoint`] to pack's own public checkpoint
/// vocabulary — pack keeps its historical `BeforeRows`/`AfterRows` spelling as its
/// public surface while sharing the underlying two-sample law with every other
/// [`crate::FallibleDatasetView`] consumer.
impl From<DrainCheckpoint> for PackCheckpoint {
    /// Preserve which checkpoint fired: `Before` and `After` carry the same
    /// two-sample meaning as [`DrainCheckpoint`], only spelled in pack's own
    /// public vocabulary.
    fn from(checkpoint: DrainCheckpoint) -> Self {
        match checkpoint {
            DrainCheckpoint::Before => Self::BeforeRows,
            DrainCheckpoint::After => Self::AfterRows,
        }
    }
}

/// Why building or opening a pack container failed.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PackError<E = core::convert::Infallible> {
    /// A pack ceiling or native allocation refused the operation.
    Storage(StorageError),
    /// A referenced dictionary term cannot occupy this RDF position.
    InvalidPosition {
        /// One-based dictionary identifier of the term.
        term: u64,
        /// Native RDF positional refusal.
        cause: crate::RdfDiagnostic,
    },
    /// The buffer's leading 8 bytes are not `MAGIC`.
    BadMagic,
    /// The header's `version` field is not `FORMAT_VERSION`.
    UnsupportedVersion(u32),
    /// The buffer ended before all the bytes the header/directory/a section
    /// span promised were present.
    Truncated,
    /// The buffer's header or directory was internally inconsistent (a bad
    /// section count, an out-of-fixed-order section tag, an offset/length
    /// that overflows, or the header's `flags`/`n_terms` fields disagreeing
    /// with the values recomputed from the decoded sections).
    Malformed(&'static str),
    /// A section's recomputed SHA-256 disagreed with its stored directory
    /// digest — the section's bytes were altered after
    /// [`PackBuilder::build_bytes`] wrote them. `kind` is the section's
    /// directory tag (`SECTION_DICT`/`SECTION_TRIPLES`/`SECTION_SIDE`).
    SectionDigestMismatch {
        /// The mismatched section's directory tag.
        kind: u32,
    },
    /// [`crate::rdfc12::try_canonicalize_with`] (a version 1 pack) or [`crate::try_canonicalize_view`] (a version 2 pack) REFUSED to compute the dataset's canonical
    /// digest. The typed [`CanonError`] says which refusal it was, and the
    /// distinction matters to whoever is holding the pack: a
    /// [`CanonError::BudgetExceeded`] dataset is well-formed but pathologically
    /// symmetric, while a [`CanonError::ReservedVocabulary`] one carries IRIs whose
    /// acceptance would have let a different dataset forge this pack's identity.
    /// Collapsing them into one variant would have made the second unreportable.
    CanonRefused(CanonError<E>),
    /// Importing or freezing the decoded RDF surface failed with its native cause.
    Materialization(super::certify::DatasetMaterializationError<E>),
    /// [`super::certify::verify_pack`]'s independent canonical recompute over the
    /// pack's own decoded contents disagreed with the header's stored
    /// `rdfc_digest` field. Unlike [`Self::SectionDigestMismatch`], this is NOT a
    /// byte-corruption signal `from_bytes` can see on its own: the `rdfc_digest`
    /// header field sits outside the section directory's SHA-256 coverage (see
    /// [module docs](self)), so a pack whose digest field was tampered with still
    /// opens cleanly — this variant is the certified-projection defense that
    /// catches exactly that case.
    RdfcDigestMismatch {
        /// The digest recorded in the pack's header.
        expected: [u8; 32],
        /// The digest independently recomputed from the pack's own decoded
        /// contents.
        computed: [u8; 32],
    },
    /// The source [`crate::FallibleDatasetView`] handed to
    /// [`PackBuilder::build_view_bytes`] reported an operational failure at one of
    /// the two checkpoints that method samples, so no bytes were produced.
    ///
    /// Distinct from every other variant here: nothing is wrong with the FORMAT.
    /// The container never got a complete reading of its source, and a pack is a
    /// claim about a dataset's whole content — publishing one over a partial read
    /// would be the silent truncation this variant exists to refuse.
    ViewNotReady {
        /// Which checkpoint observed the failure.
        checkpoint: PackCheckpoint,
        /// The original read or term-identity failure, retained without formatting.
        cause: crate::TermLookupError<E>,
    },
    /// Dictionary construction or decoding failed.
    Dict(PackDictError),
    /// The TRIPLES section failed to decode.
    Triples(PackTriplesError),
    /// The SIDE section failed to decode.
    Side(PackSideError),
}

impl<E: purrdf_hash::error::StructuredError> purrdf_hash::error::StructuredError for PackError<E> {
    purrdf_hash::error_visit! {
        Storage(cause) => "pack-storage" { "cause" => Cause(cause) },
        InvalidPosition { term, cause } => "pack-invalid-position" {
            "term" => Unsigned(u128::from(*term)),
            "cause" => Cause(cause),
        },
        BadMagic => "pack-bad-magic" {},
        UnsupportedVersion(version) => "pack-unsupported-version" {
            "version" => Unsigned(u128::from(*version)),
        },
        Truncated => "pack-truncated" {},
        Malformed(message) => "pack-malformed" { "message" => Text(message) },
        SectionDigestMismatch { kind } => "pack-section-digest-mismatch" {
            "kind" => Unsigned(u128::from(*kind)),
        },
        CanonRefused(cause) => "pack-canonical-refusal" { "cause" => Cause(cause) },
        Materialization(cause) => "pack-materialization" { "cause" => Cause(cause) },
        RdfcDigestMismatch { expected, computed } => "pack-rdfc-digest-mismatch" {
            "expected" => Bytes(expected),
            "computed" => Bytes(computed),
        },
        ViewNotReady { checkpoint, cause } => "pack-view-not-ready" {
            "checkpoint" => Record(checkpoint),
            "cause" => Cause(cause),
        },
        Dict(cause) => "pack-dictionary" { "cause" => Cause(cause) },
        Triples(cause) => "pack-triples" { "cause" => Cause(cause) },
        Side(cause) => "pack-side" { "cause" => Cause(cause) },
    }
}

impl<E: std::fmt::Display> std::fmt::Display for PackError<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Storage(cause) => cause.fmt(f),
            Self::InvalidPosition { term, cause } => {
                write!(f, "pack-container: term {term}: {cause}")
            }
            Self::BadMagic => write!(f, "pack-container: bad magic"),
            Self::UnsupportedVersion(v) => {
                write!(f, "pack-container: unsupported format version {v}")
            }
            Self::Truncated => write!(f, "pack-container: truncated input"),
            Self::Malformed(reason) => write!(f, "pack-container: malformed input: {reason}"),
            Self::SectionDigestMismatch { kind } => write!(
                f,
                "pack-container: section {kind} failed its SHA-256 integrity check"
            ),
            Self::CanonRefused(err) => {
                write!(f, "pack-container: canonicalization refused: {err}")
            }
            Self::Materialization(cause) => {
                write!(f, "pack-container: materialization refused: {cause}")
            }
            Self::RdfcDigestMismatch { expected, computed } => {
                write!(
                    f,
                    "pack-container: canonical-identity digest mismatch: header claims {}, recomputed {}",
                    purrdf_hash::hex::Lower(expected),
                    purrdf_hash::hex::Lower(computed)
                )
            }
            Self::ViewNotReady { checkpoint, cause } => write!(
                f,
                "pack-container: source view not ready {checkpoint}: {cause}"
            ),
            Self::Dict(e) => write!(f, "pack-container: dict section: {e}"),
            Self::Triples(e) => write!(f, "pack-container: triples section: {e}"),
            Self::Side(e) => write!(f, "pack-container: side section: {e}"),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for PackError<E> {
    /// The original section, reader, materialization or canonicalization cause.
    /// Container-level facts such as a bad magic or mismatched digest have no
    /// underlying error and remain terminal in the standard source chain.
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Storage(cause) => Some(cause),
            Self::InvalidPosition { cause, .. } => Some(cause),
            Self::Dict(inner) => Some(inner),
            Self::Triples(inner) => Some(inner),
            Self::Side(inner) => Some(inner),
            Self::BadMagic
            | Self::UnsupportedVersion(_)
            | Self::Truncated
            | Self::Malformed(_)
            | Self::SectionDigestMismatch { .. }
            | Self::RdfcDigestMismatch { .. } => None,
            Self::CanonRefused(inner) => Some(inner),
            Self::Materialization(cause) => Some(cause),
            Self::ViewNotReady { cause, .. } => Some(cause),
        }
    }
}

purrdf_lex::variant_from!(impl<E> PackError<E> { Dict(PackDictError), Storage(StorageError) });

// ---------------------------------------------------------------------------
// PackBuilder — the offline factory writer.
// ---------------------------------------------------------------------------

/// The offline factory writer: assembles a self-contained, byte-deterministic
/// pack file from an [`RdfDataset`] or from any shared
/// [`FallibleDatasetView`] over the same content. See the [module docs](self) for
/// the exact on-disk layout and the one-encoder guarantee the two share.
#[derive(Debug, Clone, Copy)]
pub struct PackBuilder;

impl PackBuilder {
    /// Build the complete pack file for `dataset`: encode the dictionary,
    /// bitmap-triples, and RDF 1.2 side-tables (in that fixed order), compute
    /// the digest of the dataset's canonical line sequence (format version 2),
    /// and frame everything into the on-disk
    /// container format (see the [module docs](self)).
    ///
    /// Deterministic: byte-identical output for the same dataset across calls
    /// (no hash-iteration order, wall-clock, or RNG reaches the output).
    ///
    /// A delegation to [`build_view_bytes`](Self::build_view_bytes) through the
    /// frozen dataset's own view impl, so this and the shared-view surface are one
    /// encoder by construction rather than by agreement.
    ///
    /// # Errors
    ///
    /// [`PackError::CanonRefused`] if canonicalization refuses the dataset — its
    /// call budget exhausted by a pathologically symmetric blank graph, or an IRI
    /// found in the canonicalization profile's reserved namespace. Propagates
    /// storage errors and any failure to open the encoded sections.
    pub fn build_bytes(
        dataset: &RdfDataset,
        control: &mut crate::CanonicalizationControl<'_>,
    ) -> Result<Vec<u8>, PackError> {
        // ONE ENCODER. The frozen dataset IS a `FallibleDatasetView` whose status
        // is `Ready` by construction, so the flat surface is a delegation through
        // the very core the view surface runs — not a second definition of "write
        // a pack". Flat/view byte parity is structural rather than tested into
        // existence, and neither checkpoint can refuse an infallible source.
        Self::build_view_bytes(dataset, control)
    }

    /// Build the complete pack file for any [`FallibleDatasetView`] — a composite,
    /// a delta snapshot, a graph selection over one, or a frozen dataset — WITHOUT
    /// materializing it first.
    ///
    /// Byte-identical to [`build_bytes`](Self::build_bytes) over a flat dataset
    /// holding the same content, because it IS that function's body: the dict,
    /// triples and side encoders read the [`DatasetView`] seam and resolve every
    /// term to its value, so nothing view-local survives into the output and the
    /// section order, the unified id space and the canonical-identity digest are
    /// all functions of content alone.
    ///
    /// # Declaration-only graphs
    ///
    /// A named graph the view lists in [`DatasetView::named_graphs`] that owns no
    /// quad, reifier or annotation row is written as a zero-row TRIPLES partition,
    /// exactly as [`build_bytes`](Self::build_bytes) writes it for the frozen dataset
    /// that declared it, so the declaration survives the pack (see "Named-graph
    /// declarations" in the [module docs](self)).
    ///
    /// # Operational refusal
    ///
    /// A fallible view's status is sampled TWICE — before a single row is drained,
    /// and again after every row has been drained and the identity digest taken —
    /// through the shared [`checkpointed_drain`] helper (sample twice; neither
    /// sample Ready ⇒ nothing partial is published). A view that faults mid-read
    /// stops yielding rather than erroring, so without the second sample this would
    /// frame a pack over a truncation and stamp it with a digest of the truncated
    /// content.
    ///
    /// # Errors
    ///
    /// [`PackError::ViewNotReady`] if either checkpoint observed an operational
    /// failure; [`PackError::CanonRefused`] if canonicalization refuses the view —
    /// its call budget exhausted by a pathologically symmetric blank graph, or an
    /// IRI found in the canonicalization profile's reserved namespace.
    /// Propagates storage errors and any failure to open the encoded sections.
    /// The returned error retains the reader's native cause, including term lookup
    /// classification, without calling `Display` or `Debug`. Explicit formatting
    /// remains available when the caller requests a human diagnostic.
    pub fn build_view_bytes<D: FallibleDatasetView>(
        view: &D,
        control: &mut crate::CanonicalizationControl<'_>,
    ) -> Result<Vec<u8>, PackError<D::ReadError>> {
        Self::build_view_bytes_bounded(view, control, PackLimits::UNBOUNDED)
    }

    /// Encode a stable view under independent pack and canonical search limits.
    /// Charge source handles and rows before sorting, and the complete serialized
    /// size including alignment before allocating the final output.
    ///
    /// # Errors
    /// Returns the same failures as [`Self::build_view_bytes`] and typed capacity
    /// failures for exceeded dimensions. Neither source checkpoint publishes a prefix.
    pub fn build_view_bytes_bounded<D: FallibleDatasetView>(
        view: &D,
        control: &mut crate::CanonicalizationControl<'_>,
        limits: PackLimits,
    ) -> Result<Vec<u8>, PackError<D::ReadError>> {
        match checkpointed_drain(view, |view| encode_view(view, control, limits)) {
            Ok(result) => result,
            Err(failure) => Err(PackError::ViewNotReady {
                checkpoint: PackCheckpoint::from(failure.checkpoint),
                cause: crate::TermLookupError::Read(failure.error),
            }),
        }
    }

    /// A public convenience alias for [`build_bytes`](Self::build_bytes) —
    /// the entry point the `DatasetView`-over-`PackView` seam re-exports.
    ///
    /// # Errors
    ///
    /// Identical to [`build_bytes`](Self::build_bytes).
    pub fn from_dataset(
        dataset: &RdfDataset,
        control: &mut crate::CanonicalizationControl<'_>,
    ) -> Result<Vec<u8>, PackError> {
        Self::build_bytes(dataset, control)
    }
}

fn source_read_error<E>(error: crate::TermLookupError<E>) -> PackError<E> {
    PackError::ViewNotReady {
        checkpoint: PackCheckpoint::AfterRows,
        cause: error,
    }
}

/// Both builders derive the sections, capabilities and canonical digest
/// from the same view. Only a reader needs a sorted graph index.
fn encode_view<D: DatasetView>(
    view: &D,
    control: &mut crate::CanonicalizationControl<'_>,
    limits: PackLimits,
) -> Result<Vec<u8>, PackError<D::ReadError>> {
    let (encoded_dict, ids) =
        PackDict::encode_with_ids(view, limits).map_err(|error| match error {
            EncodeError::Source(source) => source_read_error(source),
            EncodeError::Storage(error) => PackError::Dict(PackDictError::Storage(error)),
        })?;
    let resolve = |id| {
        ids.get(&id)
            .copied()
            .ok_or(crate::TermLookupError::ForeignId)
    };
    let dict_bytes = encoded_dict.to_bytes();
    let n_terms = encoded_dict.n_terms();
    let (dict, expansion) = PackDict::open_bounded(&dict_bytes, n_terms, limits)?;
    let mut rows = Rows::new(limits, &dict);

    let triples_bytes = Triples::encode_using(view, resolve).map_err(source_read_error)?;
    let triples_ref = TriplesRef::open(&triples_bytes, &mut rows).map_err(PackError::Triples)?;

    let side_bytes = SideTables::encode_using(&dict, view, resolve).map_err(source_read_error)?;
    drop(ids);
    let side_ref = SideTablesRef::open(&side_bytes, &mut rows).map_err(PackError::Side)?;

    admit_roots(&dict, &expansion, &triples_ref, &side_ref, limits)?;
    let base_named_graphs = triples_ref.named_graph_ids().next().is_some();
    let capabilities = side::capabilities(&dict, &side_ref, base_named_graphs);

    // Recomputed from the pack's OWN sections, never copied from the source view's
    // `capabilities()` claim — the header must describe what was actually written.
    let canonicalized =
        try_canonical_digest_view(view, control).map_err(PackError::CanonRefused)?;
    let rdfc_digest = *canonicalized.as_bytes();

    assemble(
        limits,
        n_terms,
        capabilities,
        rdfc_digest,
        &dict_bytes,
        &triples_bytes,
        &side_bytes,
    )
    .map_err(PackError::Storage)
}

/// Assemble the header + directory + 8-byte-aligned section bytes, in the
/// fixed `[DICT, TRIPLES, SIDE]` order — the single place [`build_bytes`]'s
/// layout decisions live, so the [module docs](self) table and this function
/// are the only two places that need to agree.
fn assemble(
    limits: PackLimits,
    n_terms: u64,
    capabilities: RdfStoreCapabilities,
    rdfc_digest: [u8; 32],
    dict_bytes: &[u8],
    triples_bytes: &[u8],
    side_bytes: &[u8],
) -> Result<Vec<u8>, StorageError> {
    let sections: [(u32, &[u8]); SECTION_COUNT] = [
        (SECTION_DICT, dict_bytes),
        (SECTION_TRIPLES, triples_bytes),
        (SECTION_SIDE, side_bytes),
    ];
    let digests: [[u8; 32]; SECTION_COUNT] = std::array::from_fn(|i| Sha256::digest(sections[i].1));

    // First pass: compute every section's absolute, 8-byte-aligned offset.
    let mut offsets = [0u64; SECTION_COUNT];
    // The sections are in memory, so no offset can outgrow a `u64`.
    let mut cursor = ((HEADER_LEN + SECTION_COUNT * ENTRY_LEN) as u64).next_multiple_of(8);
    for (i, (_, bytes)) in sections.iter().enumerate() {
        offsets[i] = cursor;
        cursor = cursor
            .checked_add(bytes.len() as u64)
            .ok_or(StorageError::SizeOverflow)?;
        if i + 1 < SECTION_COUNT {
            cursor = cursor
                .checked_next_multiple_of(8)
                .ok_or(StorageError::SizeOverflow)?;
        }
    }

    limits.check(CapacitySpace::PackBytes, u128::from(cursor))?;
    let mut out = Vec::new();
    out.try_reserve_exact(usize::try_from(cursor).map_err(|_| StorageError::SizeOverflow)?)
        .map_err(|_| StorageError::AllocationFailed)?;

    // -- Header ---------------------------------------------------------
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    out.extend_from_slice(&capabilities_to_flags(capabilities).to_le_bytes());
    out.extend_from_slice(&n_terms.to_le_bytes());
    out.extend_from_slice(&(SECTION_COUNT as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // reserved
    out.extend_from_slice(&rdfc_digest);
    debug_assert_eq!(out.len(), HEADER_LEN);

    // -- Section directory ------------------------------------------------
    for (i, (kind, bytes)) in sections.iter().enumerate() {
        out.extend_from_slice(&kind.to_le_bytes());
        out.extend_from_slice(&offsets[i].to_le_bytes());
        out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        out.extend_from_slice(&digests[i]);
    }
    debug_assert_eq!(out.len(), HEADER_LEN + SECTION_COUNT * ENTRY_LEN);

    // -- Section bytes, 8-byte aligned, zero-padded between sections ------
    for (i, (_, bytes)) in sections.iter().enumerate() {
        while (out.len() as u64) < offsets[i] {
            out.push(0);
        }
        out.extend_from_slice(bytes);
    }
    debug_assert_eq!(out.len() as u64, cursor);

    Ok(out)
}

fn admit_roots<E>(
    dict: &PackDict,
    expansion: &super::dict::Expansion,
    triples: &TriplesRef<'_>,
    side: &SideTablesRef<'_>,
    limits: PackLimits,
) -> Result<crate::FastSet<u64>, PackError<E>> {
    // A borrowed query does not run the materializer. Check positional
    // constraints on the compact columns before exposing any rows.
    dict.check_triple_positions()?;
    triples.check_positions(dict)?;
    side.check_positions(dict)?;
    let mut nodes = 0u128;
    let mut charge = |id: u64| {
        if id == 0 || id > dict.n_terms() {
            return Err(PackError::Malformed("pack: row references an unknown term"));
        }
        nodes += expansion.nodes(id) as u128;
        limits.check(CapacitySpace::PackExpansion, nodes)?;
        Ok(())
    };
    let mut graphs = 0u128;
    for id in triples.named_graph_ids() {
        graphs += 1;
        charge(id)?;
        dict.check_position(id, crate::ir::validate::Position::Graph)?;
    }
    let mut extra = crate::FastSet::default();
    for id in side.graph_references() {
        if !triples.has_named_graph(id) && !extra.contains(&id) {
            graphs += 1;
            limits.check(CapacitySpace::PackGraphs, graphs)?;
            charge(id)?;
            dict.check_position(id, crate::ir::validate::Position::Graph)?;
            extra
                .try_reserve(1)
                .map_err(|_| StorageError::AllocationFailed)?;
            extra.insert(id);
        }
    }
    // The column readers have already checked every non-graph id against
    // the dictionary. Only expanded occurrence budgets require a row walk.
    if limits.expanded != usize::MAX {
        for (s, p, o, g) in triples
            .all_quads()
            .chain(side.reifier_quads())
            .chain(side.annotation_quads())
        {
            for id in [s, p, o].into_iter().chain(g) {
                charge(id)?;
            }
        }
    }
    Ok(extra)
}

// ---------------------------------------------------------------------------
// PackView — the zero-copy reader.
// ---------------------------------------------------------------------------

/// A pack's complete borrowed bytes, kept for its content identity; `Debug` shows
/// their length, not their contents.
pub(super) struct ContainerBytes<'a>(pub(super) &'a [u8]);

impl std::fmt::Debug for ContainerBytes<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ContainerBytes({} bytes)", self.0.len())
    }
}

/// The zero-copy, borrowed reader over [`PackBuilder::build_bytes`]'s output.
/// Owns the decoded [`PackDict`] (an arena the dictionary's PFC sections are
/// decompressed into once, at open time) and borrows the bitmap-triples and
/// side-table sections directly from the input buffer — see the
/// [module docs](self) for the exact on-disk layout and the fail-closed
/// verification [`from_bytes`](Self::from_bytes) performs.
#[derive(Debug)]
pub struct PackView<'a> {
    /// The authenticated complete representation the identity is a digest of.
    pub(super) bytes: ContainerBytes<'a>,
    /// Sealed on the first identity request; opening computes nothing.
    pub(super) snapshot_identity: std::sync::OnceLock<purrdf_hash::hex::Digest32>,
    dict: PackDict,
    triples: TriplesRef<'a>,
    side: SideTablesRef<'a>,
    /// Unique statement-only graph names in pack rank order.
    pub(super) side_graphs: Vec<u64>,
    capabilities: RdfStoreCapabilities,
    rdfc_digest: [u8; 32],
    format_version: u32,
}

impl<'a> PackView<'a> {
    /// Check the structure of exactly one pack. Use [`Self::verify`] to
    /// compare the canonical RDF identity with the claim in its header.
    ///
    /// Fails closed, in order: magic, format version, section count, then
    /// EACH section's SHA-256 against its stored directory digest (before any
    /// section's bytes are handed to its own reader), then each submodule's
    /// own structural validation, the RDF position of every reference and
    /// the header counts and flags.
    ///
    /// # Errors
    ///
    /// See [`PackError`]'s variants for every failure this can return.
    pub fn from_bytes(bytes: &'a [u8]) -> Result<Self, PackError> {
        Self::from_bytes_bounded(bytes, PackLimits::UNBOUNDED)
    }

    /// Open the original bytes with explicit admission before dictionary expansion,
    /// partition allocation and row validation. A successful open retains the
    /// decoded dictionary and borrows the packed columns. The RDF digest remains a claim.
    ///
    /// # Errors
    /// Returns [`PackError`] for an exceeded limit or structural failure.
    pub fn from_bytes_bounded(bytes: &'a [u8], limits: PackLimits) -> Result<Self, PackError> {
        limits.check(CapacitySpace::PackBytes, bytes.len() as u128)?;
        if bytes.len() < HEADER_LEN {
            return Err(PackError::Truncated);
        }
        if bytes[0..8] != MAGIC {
            return Err(PackError::BadMagic);
        }

        // Every field is little-endian at its offset (see the module docs'
        // header table), read through `crate::bytes`.
        let version = read_u32_le(bytes, 8).ok_or(PackError::Truncated)?;
        if version != FORMAT_VERSION && version != FORMAT_VERSION_RDFC12 {
            return Err(PackError::UnsupportedVersion(version));
        }
        let flags = read_u32_le(bytes, 12).ok_or(PackError::Truncated)?;
        let n_terms = read_u64_le(bytes, 16).ok_or(PackError::Truncated)?;
        let section_count = read_u32_le(bytes, 24).ok_or(PackError::Truncated)?;
        if read_u32_le(bytes, 28) != Some(0) {
            return Err(PackError::Malformed("container: nonzero reserved word"));
        }
        let rdfc_digest: [u8; 32] = *bytes[32..].first_chunk().ok_or(PackError::Truncated)?;

        if section_count as usize != SECTION_COUNT {
            return Err(PackError::Malformed(
                "container: unexpected section count in header",
            ));
        }

        let dir_len = SECTION_COUNT * ENTRY_LEN;
        if bytes.len() < HEADER_LEN + dir_len {
            return Err(PackError::Truncated);
        }

        let mut section_bytes: [&'a [u8]; SECTION_COUNT] = [&[], &[], &[]];
        let mut cursor = HEADER_LEN + dir_len;
        for (i, &expected_kind) in SECTION_KINDS.iter().enumerate() {
            let entry = HEADER_LEN + i * ENTRY_LEN;
            let kind = read_u32_le(bytes, entry).ok_or(PackError::Truncated)?;
            let offset = read_u64_le(bytes, entry + 4).ok_or(PackError::Truncated)?;
            let len = read_u64_le(bytes, entry + 12).ok_or(PackError::Truncated)?;
            let stored_digest: [u8; 32] = *bytes[entry + 20..]
                .first_chunk()
                .ok_or(PackError::Truncated)?;

            if kind != expected_kind {
                return Err(PackError::Malformed(
                    "container: section directory tag out of fixed order",
                ));
            }
            let offset = usize::try_from(offset)
                .map_err(|_| PackError::Malformed("container: section offset exceeds usize"))?;
            // The previous extent is inside a slice, so rounding it up by
            // at most seven bytes always fits usize.
            if offset != cursor.next_multiple_of(8) {
                return Err(PackError::Malformed("container: unexpected section offset"));
            }
            if bytes
                .get(cursor..offset)
                .ok_or(PackError::Truncated)?
                .iter()
                .any(|&b| b != 0)
            {
                return Err(PackError::Malformed("container: nonzero section padding"));
            }
            let len = usize::try_from(len)
                .map_err(|_| PackError::Malformed("container: section length exceeds usize"))?;
            let end = offset
                .checked_add(len)
                .ok_or(PackError::Malformed("container: section span overflows"))?;
            let slice = bytes.get(offset..end).ok_or(PackError::Truncated)?;

            let actual_digest: [u8; 32] = Sha256::digest(slice);
            if actual_digest != stored_digest {
                return Err(PackError::SectionDigestMismatch { kind });
            }
            section_bytes[i] = slice;
            cursor = end;
        }
        if cursor != bytes.len() {
            return Err(PackError::Malformed("container: trailing pack bytes"));
        }

        let (dict, expansion) = PackDict::open_bounded(section_bytes[0], n_terms, limits)?;
        let mut rows = Rows::new(limits, &dict);
        let triples = TriplesRef::open(section_bytes[1], &mut rows).map_err(PackError::Triples)?;
        let side = SideTablesRef::open(section_bytes[2], &mut rows).map_err(PackError::Side)?;

        let extra = admit_roots(&dict, &expansion, &triples, &side, limits)?;
        let base_named_graphs = triples.named_graph_ids().next().is_some();
        let capabilities = side::capabilities(&dict, &side, base_named_graphs);

        if flags != capabilities_to_flags(capabilities) {
            return Err(PackError::Malformed(
                "container: header capability flags disagree with the recomputed capabilities",
            ));
        }

        let mut side_graphs = Vec::new();
        side_graphs
            .try_reserve_exact(extra.len())
            .map_err(|_| StorageError::AllocationFailed)?;
        side_graphs.extend(extra);
        side_graphs.sort_unstable();
        Ok(Self {
            bytes: ContainerBytes(bytes),
            snapshot_identity: std::sync::OnceLock::new(),
            dict,
            triples,
            side,
            side_graphs,
            capabilities,
            rdfc_digest,
            format_version: version,
        })
    }

    /// The header's format version: `2` for a pack whose `rdfc_digest` is the
    /// canonical line-sequence digest, `1` for one recorded under RDFC-1.0.
    #[must_use]
    pub const fn format_version(&self) -> u32 {
        self.format_version
    }

    /// Whether the header's digest is the RDFC-1.0 SHA-256 of a pack written
    /// before the canonical line sequence.
    #[must_use]
    pub const fn is_rdfc12(&self) -> bool {
        self.format_version == FORMAT_VERSION_RDFC12
    }

    /// The decoded, owned value dictionary.
    #[must_use]
    pub fn dict(&self) -> &PackDict {
        &self.dict
    }

    /// The borrowed, zero-copy bitmap-triples reader.
    #[must_use]
    pub fn triples(&self) -> &TriplesRef<'a> {
        &self.triples
    }

    /// The borrowed, zero-copy RDF 1.2 side-tables reader.
    #[must_use]
    pub fn side(&self) -> &SideTablesRef<'a> {
        &self.side
    }

    /// The pack's [`RdfStoreCapabilities`], computed from the dictionary and
    /// side-tables at open time (see [`super::side::capabilities`]) and
    /// cross-checked against the header's `flags` field.
    #[must_use]
    pub fn capabilities(&self) -> RdfStoreCapabilities {
        self.capabilities
    }

    /// The canonical-identity digest recorded in the header at build time: the
    /// digest of the dataset's canonical line sequence for format version `2`, the
    /// SHA-256 of its RDFC-1.0 canonical N-Quads for version `1`
    /// ([`Self::format_version`]). A caller can independently re-canonicalize and
    /// compare to certify the pack matches a claimed dataset identity.
    #[must_use]
    pub fn rdfc_digest(&self) -> [u8; 32] {
        self.rdfc_digest
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_and_directory_constants_agree() {
        // HEADER_LEN and ENTRY_LEN are documented as fixed numbers in the
        // module docs' tables; pin them here so a future edit that changes
        // the layout is forced to update the docs in the same diff.
        assert_eq!(HEADER_LEN, 64);
        assert_eq!(ENTRY_LEN, 52);
        assert_eq!(HEADER_LEN + SECTION_COUNT * ENTRY_LEN, 220);
        assert_eq!(
            (HEADER_LEN + SECTION_COUNT * ENTRY_LEN).next_multiple_of(8),
            224
        );
    }

    #[test]
    fn capability_flags_preserve_the_wire_bit_positions() {
        let caps = RdfStoreCapabilities {
            named_graphs: true,
            quoted_triples: false,
            reifiers: true,
            annotations: false,
            source_locations: true,
            loss_records: false,
            lookaside: true,
        };
        assert_eq!(capabilities_to_flags(caps), 0b0101_0101);
        let none = RdfStoreCapabilities::plain_rdf();
        assert_eq!(capabilities_to_flags(none), 0);

        let all = RdfStoreCapabilities {
            named_graphs: true,
            quoted_triples: true,
            reifiers: true,
            annotations: true,
            source_locations: true,
            loss_records: true,
            lookaside: true,
        };
        let flags = capabilities_to_flags(all);
        assert_eq!(flags, 0b0111_1111);
    }

    #[test]
    fn one_queryable_pack_owns_exactly_its_sections_and_dictionary() {
        let valid = include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/goldens/pack_small_v2.bin"
        ));
        let opened = PackView::from_bytes(valid).unwrap();
        let check = |bytes: &[u8]| {
            let ordinary = PackView::from_bytes(bytes).unwrap_err();
            let bounded = PackView::from_bytes_bounded(bytes, PackLimits::default()).unwrap_err();
            assert_eq!(ordinary, bounded);
            ordinary
        };
        for at in [
            15,
            28,
            HEADER_LEN + 4,
            HEADER_LEN + ENTRY_LEN * SECTION_COUNT,
        ] {
            let mut edited = *valid;
            edited[at] ^= 0x80;
            assert!(matches!(check(&edited), PackError::Malformed(_)));
        }
        let mut extended = valid.to_vec();
        extended.push(0);
        assert!(matches!(check(&extended), PackError::Malformed(_)));

        // Rebuild the enclosing lengths and checksums so each section
        // decoder must establish its own exact extent.
        let sections = std::array::from_fn::<_, SECTION_COUNT, _>(|i| {
            let entry = HEADER_LEN + i * ENTRY_LEN;
            let start = read_u64_le(valid, entry + 4).unwrap() as usize;
            let len = read_u64_le(valid, entry + 12).unwrap() as usize;
            valid[start..start + len].to_vec()
        });
        let frame = |[dict, triples, side]: &[Vec<u8>; SECTION_COUNT]| {
            assemble(
                PackLimits::default(),
                opened.dict().n_terms(),
                opened.capabilities(),
                opened.rdfc_digest(),
                dict,
                triples,
                side,
            )
            .unwrap()
        };
        assert_eq!(&frame(&sections), valid);
        for i in 0..SECTION_COUNT {
            let mut changed = sections.clone();
            changed[i].push(0);
            assert!(matches!(
                check(&frame(&changed)),
                PackError::Dict(_) | PackError::Triples(_) | PackError::Side(_)
            ));
        }
        // Re-encode the actual base columns with in-range identifiers
        // that cannot play the corresponding RDF roles.
        let named = opened.quads().find(|row| row.g.is_some()).unwrap();
        let triple = opened.reifier_quads().next().unwrap().o;
        for (bad, code) in [
            (named.s, "rdf-ir-triple-subject"),
            (named.p, "rdf-ir-predicate-not-iri"),
            (named.g.unwrap(), "rdf-ir-graph-name-invalid"),
        ] {
            let mut changed = sections.clone();
            changed[1] = Triples::encode_using(&opened, |id| {
                Ok(if id == bad { triple.get() } else { id.get() })
            })
            .unwrap();
            let PackError::InvalidPosition { term, cause } = check(&frame(&changed)) else {
                panic!("invalid role must retain the term and original cause");
            };
            assert_eq!(term, triple.get());
            assert_eq!(cause.code, code);
        }
        // The reifier predicate must match the one reconstruction supplies.
        let mut changed = sections;
        let other = opened.quads().next().unwrap().p.get();
        for id in [other, opened.dict().n_terms() + 1] {
            changed[2][1..9].copy_from_slice(&id.to_le_bytes());
            assert!(matches!(
                check(&frame(&changed)),
                PackError::Side(PackSideError::Malformed("side: invalid reifies predicate"))
            ));
        }
    }

    #[test]
    fn assemble_places_sections_on_8_byte_boundaries() {
        let caps = RdfStoreCapabilities::plain_rdf();
        let dict_bytes = vec![1u8; 3]; // deliberately NOT a multiple of 8
        let triples_bytes = vec![2u8; 5];
        let side_bytes = vec![3u8; 1];
        let bytes = assemble(
            PackLimits::UNBOUNDED,
            0,
            caps,
            [0u8; 32],
            &dict_bytes,
            &triples_bytes,
            &side_bytes,
        )
        .unwrap();

        for index in 0..SECTION_COUNT {
            let offset =
                read_u64_le(&bytes, HEADER_LEN + index * ENTRY_LEN + 4).expect("a directory entry");
            assert_eq!(offset % 8, 0, "section offset must be 8-byte aligned");
        }
    }
}
