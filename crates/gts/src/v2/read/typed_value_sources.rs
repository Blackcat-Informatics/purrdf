// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Selection over typed value source occurrences.

use core::num::NonZeroUsize;

use super::binding_sources::{SourceIndexEntry, SourceIndexRead, SourcePlan};
use crate::v2::sealing::SealingInputs;
use crate::v2::summary::typed_source_key;
use crate::v2::{
    ReadError, ReadFailure, ReadLimits, SignatureInputs, SourceIndexFamily, TypedValue,
};

/// Typed value index evidence bound to one immutable image and audience.
pub struct TypedValueSourceRead<'a>(SourceIndexRead<'a>);

purrdf_hash::debug_non_exhaustive!(['a] TypedValueSourceRead<'a> {});

impl<'a> TypedValueSourceRead<'a> {
    /// Read an immutable image and retain its admitted typed value indexes.
    /// The caller authenticates the audience that the opaque label names.
    /// An incomplete read yields no usable directory.
    ///
    /// # Errors
    /// Returns the underlying whole-read or allocation failure.
    #[expect(
        clippy::result_large_err,
        reason = "preserve the native whole-read failure"
    )]
    pub fn read(
        bytes: &'a [u8],
        limits: ReadLimits,
        signatures: &SignatureInputs<'_>,
        sealing: Option<&'a SealingInputs>,
        audience: &'a [u8],
    ) -> Result<Self, ReadError> {
        SourceIndexRead::read(
            bytes,
            limits,
            signatures,
            sealing,
            audience,
            SourceIndexFamily::TypedValue,
        )
        .map(Self)
    }

    /// Read consecutive fragments of an immutable image and retain settled
    /// typed value source evidence for the authenticated audience.
    ///
    /// The forward read applies the second-generation capacity, caller
    /// nesting ceiling and work credits. Only complete framing yields a directory.
    ///
    /// # Errors
    /// Returns the native forward-read or evidence allocation failure.
    pub fn read_forward(
        bytes: &'a [u8],
        fragment_bytes: NonZeroUsize,
        limits: ReadLimits,
        signatures: SignatureInputs<'_>,
        sealing: Option<&SealingInputs>,
        audience: &'a [u8],
    ) -> Result<Self, ReadFailure> {
        crate::v2::forward::selection::read_source_indexes(
            bytes,
            fragment_bytes,
            limits,
            signatures,
            sealing,
            audience,
            SourceIndexFamily::TypedValue,
        )
        .map(Self)
    }

    /// List admitted typed value indexes in file order for the original audience.
    pub fn indexes(&self, audience: &[u8]) -> impl Iterator<Item = SourceIndexEntry> + '_ {
        self.0.indexes(audience)
    }

    /// Select source occurrences in the inclusive range and include residual
    /// locations. Endpoints share a kind. Octet endpoints must be identical,
    /// and the caller checks the exact bytes of any resulting digest candidate.
    /// The caller evaluates residuals against the range. An invalid range,
    /// unavailable claim, mismatched audience or exceeded limit yields a scan.
    ///
    /// # Errors
    /// Returns an allocation refusal at the index position.
    #[expect(
        clippy::result_large_err,
        reason = "preserve the native allocation failure"
    )]
    pub fn select(
        &self,
        index: SourceIndexEntry,
        audience: &[u8],
        range: [TypedValue<'_>; 2],
        payload_limit: u64,
        location_limit: u64,
    ) -> Result<SourcePlan, ReadError> {
        self.0.select(
            index,
            audience,
            payload_limit,
            location_limit,
            |_, limits| Ok(typed_source_key(range, limits)),
        )
    }
}
