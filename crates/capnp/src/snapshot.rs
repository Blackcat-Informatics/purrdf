// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! A versioned Data field carrying one complete PurRDF pack.

use std::{borrow::Cow, convert::Infallible, fmt};

pub use purrdf_core::ir::pack::PackLimits;
use purrdf_core::{
    CanonicalizationControl, ContentDigest, FallibleDatasetView, PackBuilder, PackError, PackView,
};
use thin_rust_error::StructuredError;

use crate::{Error, VERSION, snapshot_capnp::snapshot as wire, write::width};

/// A failure at the message boundary or within the native pack.
#[derive(Debug)]
#[non_exhaustive]
pub enum SnapshotError<E = Infallible> {
    /// Original envelope, transport or field failure.
    Envelope(Error),
    /// Original pack error, including the precise source checkpoint.
    Pack(PackError<E>),
}
thin_rust_error::variant_from!(impl<E> SnapshotError<E>{Envelope(Error), Pack(PackError<E>)});
impl<E: fmt::Display> fmt::Display for SnapshotError<E> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Envelope(e) => e.fmt(out),
            Self::Pack(e) => e.fmt(out),
        }
    }
}
impl<E: std::error::Error + 'static> std::error::Error for SnapshotError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Envelope(e) => Some(e),
            Self::Pack(e) => Some(e),
        }
    }
}
impl<E: StructuredError> StructuredError for SnapshotError<E> {
    thin_rust_error::error_visit! {
        Envelope(cause)=>"rdf-capnp-snapshot-envelope"{"cause"=>Cause(cause)},
        Pack(cause)=>"rdf-capnp-snapshot-pack"{"cause"=>Cause(cause)},
    }
}

/// A structurally admitted payload ready for repeated writes.
/// Bytes are either borrowed from the cache or owned by the sender.
#[derive(Debug)]
pub struct PreparedSnapshot<'a>(Cow<'a, [u8]>);

impl PreparedSnapshot<'static> {
    /// Read a stable source and prepare its complete pack before touching a builder.
    ///
    /// # Errors
    /// Retains the source error, canonical refusal, pack limit or Data width failure.
    pub fn build<D: FallibleDatasetView>(
        view: &D,
        control: &mut CanonicalizationControl<'_>,
        mut limits: PackLimits,
    ) -> Result<Self, SnapshotError<D::ReadError>> {
        limits.bytes = limits.bytes.min(crate::write::MAX_LIST_ELEMENTS);
        let bytes = PackBuilder::build_view_bytes_bounded(view, control, limits)?;
        Ok(Self(Cow::Owned(bytes)))
    }
}

impl<'a> PreparedSnapshot<'a> {
    /// Admit a cached pack once without encoding or recomputing RDF identity.
    ///
    /// # Errors
    /// Returns the original pack refusal or an unrepresentable Data length.
    pub fn cached(bytes: &'a [u8], limits: PackLimits) -> Result<Self, SnapshotError> {
        width::<Infallible>(bytes.len())?;
        PackView::from_bytes_bounded(bytes, limits)?;
        Ok(Self(Cow::Borrowed(bytes)))
    }

    /// The exact admitted payload for a caller-defined Data setter.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.0
    }

    /// Copy the payload once into the destination. Returns payload bytes copied.
    pub fn write(&self, mut target: wire::Builder<'_>) -> usize {
        target.set_version(0);
        target.set_pack(self.bytes());
        target.set_version(VERSION);
        self.bytes().len()
    }
}

/// The message stays live while its dictionary and borrowed columns are queried.
#[derive(Debug)]
pub struct Snapshot<'a> {
    data: &'a [u8],
    view: PackView<'a>,
}

impl<'a> Snapshot<'a> {
    /// Open a caller-defined Data field under the given pack policy.
    /// Apply transport limits before obtaining the field.
    ///
    /// # Errors
    /// Returns the native pack failure on malformed or oversized input.
    pub fn from_data(data: &'a [u8], mut limits: PackLimits) -> Result<Self, PackError> {
        limits.bytes = limits.bytes.min(crate::write::MAX_LIST_ELEMENTS);
        Ok(Self {
            data,
            view: PackView::from_bytes_bounded(data, limits)?,
        })
    }

    /// Borrow the versioned envelope and open its payload.
    ///
    /// # Errors
    /// Refuses an unknown or missing version, absent field, invalid pointer
    /// or pack failure. The stored canonical digest is still unverified.
    pub fn from_reader(
        reader: wire::Reader<'a>,
        limits: PackLimits,
    ) -> Result<Self, SnapshotError> {
        let version = reader.get_version();
        if version != VERSION {
            return Err(Error::Version(version).into());
        }
        if !reader.has_pack() {
            return Err(Error::Missing("pack").into());
        }
        Ok(Self::from_data(
            reader.get_pack().map_err(Error::from)?,
            limits,
        )?)
    }

    /// Query directly or call [`PackView::verify`] to reconstruct and check RDF identity.
    #[must_use]
    pub const fn view(&self) -> &PackView<'a> {
        &self.view
    }

    /// Hash exactly the Data field. This does not verify its RDF claim.
    #[must_use]
    pub fn exact_digest(&self) -> ContentDigest {
        ContentDigest::of(self.data)
    }

    /// Forward the same bytes without another open, encoding or canonicalization.
    #[must_use]
    pub const fn forward(&self) -> PreparedSnapshot<'a> {
        PreparedSnapshot(Cow::Borrowed(self.data))
    }
}
