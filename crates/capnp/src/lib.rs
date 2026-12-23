// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Cap’n Proto transport for RDF 1.2 values, datasets, queryable snapshots
//! and SPARQL result pages.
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

/// Bindings for independently readable SPARQL result pages.
#[path = "generated/results_capnp.rs"]
#[allow(
    missing_docs,
    missing_debug_implementations,
    clippy::expl_impl_clone_on_copy,
    clippy::needless_pass_by_ref_mut,
    clippy::semicolon_if_nothing_returned,
    clippy::unnecessary_struct_initialization,
    clippy::use_self,
    clippy::used_underscore_binding,
    reason = "These are generated bindings. The schema documents transport members."
)]
pub mod results_capnp;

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

/// Bindings for a versioned pack snapshot.
#[path = "generated/snapshot_capnp.rs"]
#[allow(
    missing_docs,
    missing_debug_implementations,
    clippy::expl_impl_clone_on_copy,
    clippy::needless_pass_by_ref_mut,
    clippy::semicolon_if_nothing_returned,
    clippy::unnecessary_struct_initialization,
    clippy::use_self,
    clippy::used_underscore_binding,
    reason = "These are generated bindings. The schema documents transport members."
)]
pub mod snapshot_capnp;

mod snapshot;
pub use snapshot::{PackLimits, PreparedSnapshot, Snapshot, SnapshotError};
mod error;
mod import;
mod nested;
mod page;
mod page_completion;
mod page_cursor;
mod page_owned;
mod page_select;
mod page_write;
mod read;
mod write;

pub use error::{Dimension, Error, Position};
pub use import::{import_datasets, import_term};
pub use nested::{TermSource, TermTarget, TermValueSource, import_nested, write_nested};
pub use page::{
    GraphItem, GraphKind, GraphRows, Membership, Page, PagePayload, Solution, Solutions,
};
pub use page_completion::{PageBound, PageCompletion};
pub use page_cursor::{
    CursorPageError, FallibleCursorPageError, write_fallible_select_cursor_page,
    write_select_cursor_page,
};
pub use page_owned::{OwnedPage, OwnedPagePayload, OwnedSolutions};
pub use page_select::{AuxiliaryGraph, write_retained_select_page};
pub use page_write::{graph_items, write_ask_page, write_graph_page};
pub use read::{Document, Flat, Packed, Payload, Term, Unpacked, WireRef};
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
    /// Maximum structural entries, including term entries, graph records,
    /// SELECT columns, rows and cells, or one ASK record. In a nested
    /// application schema each term occurrence is a separate entry.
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
