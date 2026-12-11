// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The Cap’n Proto message boundary for RDF 1.2 terms and datasets.
//!
//! Optimization guide: <https://blackcat-informatics.github.io/purrdf/guides/crates/capnp.html>

/// Bindings for the versioned RDF message and its dataset layers.
#[path = "generated/rdf_capnp.rs"]
#[allow(
    missing_docs,
    missing_debug_implementations,
    clippy::expl_impl_clone_on_copy,
    clippy::semicolon_if_nothing_returned,
    clippy::unnecessary_struct_initialization,
    clippy::use_self,
    reason = "These are generated bindings. The schema documents transport members."
)]
pub mod rdf_capnp;

/// Bindings for the child-before-parent term table.
#[path = "generated/terms_capnp.rs"]
#[allow(
    missing_docs,
    missing_debug_implementations,
    clippy::expl_impl_clone_on_copy,
    clippy::semicolon_if_nothing_returned,
    clippy::unnecessary_struct_initialization,
    clippy::use_self,
    reason = "These are generated bindings. The schema documents transport members."
)]
pub mod terms_capnp;

mod error;
mod import;
mod nested;
mod read;
mod write;

pub use error::{Dimension, Error, Position};
pub use import::{import_datasets, import_term};
pub use nested::{TermSource, TermTarget, TermValueSource, import_nested, write_nested};
pub use read::{Document, Flat, Payload, Term, Unpacked, WireRef};
pub use write::{WriteError, WriteReceipt, write_dataset, write_term};

/// The supported RDF transport schema version.
pub const VERSION: u16 = 1;

/// Admission limits for one operation.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Maximum words the Cap’n Proto reader can traverse across pointer reads.
    pub traversal_words: usize,
    /// Maximum Cap’n Proto object-pointer nesting.
    pub transport_nesting: i32,
    /// Maximum RDF triple-term depth, including nested children.
    pub term_depth: u32,
    /// Maximum transport term and statement rows processed. In a nested
    /// application schema each term occurrence is a separate row.
    pub nodes: usize,
    /// Maximum unpacked frame bytes and total logical lexical payload bytes.
    pub bytes: usize,
    /// Maximum expanded term occurrences, counting repeated dependencies.
    pub expanded_nodes: usize,
    /// Maximum native live working bytes and retained owned payload.
    pub working_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            traversal_words: 8 * 1024 * 1024,
            transport_nesting: 64,
            term_depth: 128,
            nodes: 1_000_000,
            bytes: 64 * 1024 * 1024,
            expanded_nodes: 8_000_000,
            working_bytes: 256 * 1024 * 1024,
        }
    }
}

impl Limits {
    /// Configure a caller-owned transport reader before obtaining its root.
    #[must_use]
    pub const fn reader_options(self) -> capnp::message::ReaderOptions {
        capnp::message::ReaderOptions {
            traversal_limit_in_words: Some(self.traversal_words),
            nesting_limit: self.transport_nesting,
        }
    }
}

fn bounded<E>(dimension: Dimension, used: usize, limit: usize) -> Result<(), Error<E>> {
    if used > limit {
        return Err(Error::Limit {
            dimension,
            used,
            limit,
        });
    }
    Ok(())
}

fn charge_bytes<E>(used: &mut usize, extra: usize, limit: usize) -> Result<(), Error<E>> {
    *used = import::add(*used, extra)?;
    bounded(Dimension::Bytes, *used, limit)
}

fn require<E>(valid: bool, position: Position) -> Result<(), Error<E>> {
    if valid {
        Ok(())
    } else {
        Err(Error::Kind(position))
    }
}
