// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! `purrdf-layout` — fixed state layouts: one compiled field-access table
//! over a byte image.
//!
//! Optimization guide: <https://blackcat-informatics.github.io/purrdf/guides/crates/layout.html>
//!
//! A [`LayoutSpec`] declares a logical schema (fields, records, enum
//! dictionaries and tables of immutable values) and the physical placement of
//! every field. [`Layout::compile`] validates the whole declaration before any
//! span exists and produces the immutable descriptor that every reader and
//! writer shares. A [`FieldRef`] resolves a field identifier once; with an
//! element index it addresses an exact bit [`Span`] without parsing or
//! rebuilding the image.
//!
//! # Identity
//!
//! The schema pin digests the logical schema alone. The layout pin digests
//! the schema pin and the physical placement. Both are BLAKE3 digests under
//! their own hash domains, so a release can pin them and
//! [`Layout::compile_pinned`] refuses any declaration that differs. An image
//! carries an [`Epoch`]: the caller's instance identifier and a sequence that
//! advances whenever the image moves to another layout. Handles and patches
//! are bound to the layout pin, and patches also to the epoch.
//!
//! # Representation
//!
//! Image bit `b` is bit `b % 8` of byte `b / 8`, counting from the least
//! significant bit. Element `i` of a field starts at bit
//! `offset + i * stride`. A little-endian integer of width `w` keeps its bit
//! `k` at bit `start + k`, so a byte-aligned little-endian integer has its
//! ordinary byte order and a packed field shares bytes with its neighbours.
//! A big-endian field is byte-aligned with a whole number of bytes and stores
//! its most significant byte first. Signed values are two's complement in
//! their width. A Boolean or presence bit is one for true or present. A byte
//! string occupies whole bytes in order.
//!
//! Bits that no field or reserved region occupies are padding. Padding is
//! zero in a canonical image, and an absent element stores zero. Reserved
//! regions may hold any bits. A write changes only the bits of its own span
//! and of the governing presence bit, so it preserves padding, reserved bits
//! and every neighbouring element in the same byte.
//!
//! # Admitted domain
//!
//! Integer widths are 1 to 64 bits. The layout has no floating-point kind: a
//! measured quantity is a scaled integer count with a decimal exponent and a
//! caller-supplied unit, which keeps every stored value exact. Values outside
//! a field's width, enum codes outside its dictionary and references past
//! its table are refused before any byte changes.

mod bits;
mod compile;
mod error;
mod image;
mod spec;

use std::fmt;

pub use compile::{FieldInfo, FieldRef, Kind, Layout, LayoutPins, RecordRef, Span};
pub use error::{AccessError, LayoutError, Occupant};
pub use image::{Epoch, InstanceId, Patch, RelayoutReport, StateImage};
pub use spec::{
    DictionarySpec, EntrySpec, FieldSpec, KindSpec, LayoutSpec, PhysicalSpec, PlacementSpec,
    RecordSpec, RegionSpec, SchemaSpec, TableSpec,
};

/// A fallibly allocated field table shared by images and patches.
/// Construct one with [`Layout::compile_shared`].
pub type SharedLayout = purrdf_lex::allocation::Shared<Layout>;

/// A 32-byte schema or layout identity.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Pin(pub(crate) [u8; 32]);

impl Pin {
    /// Wrap the bytes of a pinned identity.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// The identity's bytes.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Display for Pin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        purrdf_hash::hex::Lower(&self.0).fmt(f)
    }
}

impl fmt::Debug for Pin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Pin({self})")
    }
}

/// One typed element value. Byte strings borrow their source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Value<'a> {
    /// An unsigned integer.
    Unsigned(u64),
    /// A signed integer.
    Signed(i64),
    /// The stored count of a scaled field.
    Scaled(i128),
    /// A Boolean, including a presence bit.
    Boolean(bool),
    /// An enum code.
    Enum(u64),
    /// A fixed byte string.
    Bytes(&'a [u8]),
    /// A table position.
    Reference(u64),
}
