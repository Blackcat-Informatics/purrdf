// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! GTS (Graph Transport Substrate) format engine — the `gmeow-gts` `docs/GTS-SPEC.md` specification.
//!
//! A GTS file is a CBOR Sequence of one or more segments (#3.1), each an
//! append-only log: a Header followed by frames chained by BLAKE3 content-id
//! (`"id"`/`"prev"`, §6/§9.1). [`reader::read`] verifies the chain and folds
//! the log into a container fold (§7.5), degrading undecodable frames to
//! opaque nodes (§7.6) instead of aborting — the reader is total.
//!
//! This crate is the Rust counterpart of the Python reference oracle
//! (`src/purrdf_tools/gts/`); both are gated against the same frozen
//! language-neutral conformance corpus in `vectors/` (§18).
//! The Python side keeps the producer; this crate owns the format engine.
//!
//! # Examples
//!
//! Write a tiny GTS log to memory with [`writer::Writer`] and fold it back
//! with [`reader::read`]:
//!
//! ```
//! use purrdf_gts::model::{Term, TermKind};
//! use purrdf_gts::reader::read;
//! use purrdf_gts::writer::Writer;
//!
//! let iri = |value: &str| Term {
//!     kind: TermKind::Iri,
//!     value: Some(value.to_string()),
//!     datatype: None,
//!     lang: None,
//!     direction: None,
//!     reifier: None,
//!     triple: None,
//! };
//! let terms = vec![
//!     iri("http://example.org/cat"),
//!     iri("http://example.org/name"),
//!     Term {
//!         kind: TermKind::Literal,
//!         value: Some("Purr".to_string()),
//!         datatype: None,
//!         lang: Some("en".to_string()),
//!         direction: None,
//!         reifier: None,
//!         triple: None,
//!     },
//! ];
//!
//! let mut writer = Writer::new("purrdf.gts");
//! writer.add_terms(&terms);
//! writer.add_quads(&[(0, 1, 2, None)]); // (s, p, o) term ids; None = default graph
//! let bytes = writer.into_bytes();
//!
//! let graph = read(&bytes, true, None);
//! assert_eq!(graph.terms, terms);
//! assert_eq!(graph.quads, [(0, 1, 2, None)]);
//! assert!(graph.diagnostics.is_empty());
//! ```
//!
//! Optimization guide: <https://blackcat-informatics.github.io/purrdf/guides/crates/gts.html>
#![doc(
    html_logo_url = "https://raw.githubusercontent.com/Blackcat-Informatics/purrdf/main/docs/purrdf-logo.svg"
)]
#![doc(
    html_favicon_url = "https://raw.githubusercontent.com/Blackcat-Informatics/purrdf/main/docs/purrdf-logo.svg"
)]
#![forbid(unsafe_code)]

pub mod codec;
pub mod compact;
pub mod cose;
pub mod dict;
pub mod dictionary;
pub mod event_stream;
/// Fallible native visual fingerprints; key callers render original key bytes.
pub use purrdf_lex::visual_fingerprint as emojihash;
pub mod examples;
pub mod files;
#[doc(hidden)]
pub mod fixture;
pub mod from_tar;
mod lattice;
pub mod mldsa65;
mod mlkem;
/// Native FIPS 203 ML-KEM-1024 with caller-supplied entropy.
pub mod mlkem1024;
pub mod mmr;
pub mod model;
pub mod nested;
pub mod openpgp;
pub mod policy;
pub use policy::{
    ProfileFinding, Severity, SignatureTrust, TrustPolicy, evaluate_profile_policy, signature_trust,
};
pub mod reader;
mod reader_index;
mod reader_layout;
mod reader_rows;
mod reader_union;
pub mod replication;
pub mod resolution;
mod rfc3339;
pub mod segment_decode;
pub mod stream;
pub mod tar;
mod term_table;
pub mod transport;
pub mod ulid;
pub mod v2;
pub mod verify;
pub mod wire;
pub mod writer;

#[cfg(test)]
extern crate self as purrdf_gts;
#[cfg(test)]
#[path = "../examples/certification/openssl.rs"]
mod observation_trust;

/// A [`std::collections::HashMap`] keyed by the workspace's fixed-key
/// [`purrdf_hash::fixed::FixedHasher`]: no per-process seed, so the same inserts
/// iterate in the same order on every run of a build, and no runtime RNG, so it
/// stays wasm-clean. Hash order is still not a specified order: anything that
/// reaches emitted bytes sorts first.
pub(crate) type FastMap<K, V> = std::collections::HashMap<K, V, purrdf_hash::fixed::FixedState>;

/// A [`std::collections::HashSet`] hashed like [`FastMap`].
pub(crate) type FastSet<T> = std::collections::HashSet<T, purrdf_hash::fixed::FixedState>;
