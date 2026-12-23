// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Succinct, dependency-free bit-packing codecs (the `pack` kernel).
//!
//! This module tree hosts the primitives a later on-disk/serialized dataset
//! encoding (FoQ inverted lists, the value dictionary, bitmap-triples) builds on:
//! fixed-width integer vectors, rank/select bitmaps, and varint/zigzag/delta byte
//! codecs. Everything here is `std`-only (no new dependencies),
//! `wasm32-unknown-unknown`-clean (no threads, no filesystem, no wall-clock, no
//! RNG), and byte-deterministic.
//!
//! [`bits`] lands the whole primitive layer: [`bits::IntVector`]
//! (fixed-width bit-packed integers),
//! [`bits::BitVec`]/[`bits::RankSelect`] (rank1/select1/rank0/select0 succinct
//! bitmaps), and the varint/zigzag/delta-list byte helpers.
//!
//! [`dict`] lands the unified value dictionary:
//! [`dict::PackDict`] assigns ONE unified id per distinct term value —
//! regardless of role (subject, predicate, object, graph name, or structural
//! reference) — scanned from an `RdfDataset`'s base quads and side tables (see
//! that module's docs), PFC-compresses the whole sorted value list on disk,
//! and decodes into an owned, query-ready form.
//!
//! [`triples`] lands the graph-partitioned succinct bitmap-triples + FoQ
//! auxiliary indexes: [`triples::Triples::encode`] builds one
//! self-contained bitmap-triples structure per graph (partition 0 = default
//! graph) from a [`dict::PackDict`] + `RdfDataset`, and
//! [`triples::TriplesRef::from_bytes`] is the borrowed, zero-copy reader that
//! answers all 8 `(s, p, o)` pattern shapes without decompression.
//!
//! [`side`] lands the RDF 1.2 reifier/annotation side-tables:
//! [`side::SideTables::encode`] builds a self-contained encoding of every
//! reifier binding and statement annotation (in unified [`dict::PackTermId`]s)
//! from a [`dict::PackDict`] + `RdfDataset`, and [`side::SideTablesRef::from_bytes`]
//! is the borrowed, zero-copy reader that reproduces `RdfDataset::reifier_quads`,
//! `RdfDataset::annotation_quads`, and `RdfDataset::annotations_of_with_graph`
//! byte-for-byte over the unified id space.
//!
//! [`container`] lands the on-disk pack container: [`PackBuilder`]
//! frames the dict/triples/side sections' bytes into ONE fixed-layout,
//! mmap-friendly file with a section-directory integrity check (each section's
//! SHA-256, plus the dataset's canonical digest), and [`PackView`] is
//! the borrowed, zero-copy, fail-closed reader over that file — the module's
//! public face for everything this tree assembles. See [`container`]'s doc
//! comment for the exact byte layout.
//!
//! [`view`] wires [`PackView`] into the [`crate::DatasetView`] seam:
//! [`view::PackId`] is the id newtype a `PackView`-backed read mints, and
//! `impl DatasetView for PackView<'_>` answers every read-side query straight off
//! the pack's decoded dictionary + borrowed sections, with no materialization step.
//!
//! [`certify`] lands the certified-projection verifier:
//! [`certify::verify_pack`] independently reconstructs the dataset a pack claims
//! to encode (via the `DatasetView` seam) and recomputes its canonical digest
//! with the function the pack's format version names, failing closed if it disagrees with the pack's stored `rdfc_digest`
//! header field — turning a pack into a certified read-only projection of its
//! source dataset, on top of the per-section SHA-256 integrity `PackView::from_bytes`
//! already enforces.
//!
//! [`PackBuilder::build_view_bytes`] writes the very same container from any
//! [`crate::FallibleDatasetView`] — a composite, a delta, a graph selection over
//! one — through the same encoder [`PackBuilder::build_bytes`] delegates to, so a
//! stage that already holds a shared view never materializes an
//! [`crate::RdfDataset`] just to pack it, and the bytes are identical either way.
//!
//! The stable consumer surface is the small set re-exported from this module:
//! [`PackBuilder`], [`PackView`], [`restore_pack`], [`verify_pack`], and their
//! supporting identity/error types. The encoding primitives remain doc-hidden.

#[doc(hidden)]
pub mod bits;
mod limits;
pub use limits::PackLimits;
#[doc(hidden)]
pub mod certify;
#[doc(hidden)]
pub mod container;
#[doc(hidden)]
pub mod dict;
#[doc(hidden)]
pub mod side;
#[doc(hidden)]
pub mod triples;
#[doc(hidden)]
pub mod view;

#[doc(hidden)]
pub use certify::{
    DatasetMaterializationError, PackDigest, VerifiedPack, dataset_from_view, pack_digest,
    restore_pack, verify_pack, verify_pack_bytes,
};
#[doc(hidden)]
pub use container::{PackBuilder, PackCheckpoint, PackError, PackView};
#[doc(hidden)]
pub use view::PackId;
