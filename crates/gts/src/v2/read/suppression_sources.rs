// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Selection over suppression source occurrences.

use core::num::NonZeroUsize;

use super::binding_sources::{SourceIndexEntry, SourceIndexRead, SourcePlan};
use crate::v2::sealing::SealingInputs;
use crate::v2::summary::probe_suppression_key;
use crate::v2::{
    RdfFold, ReadError, ReadFailure, ReadLimits, SignatureInputs, SourceIndexFamily, Suppression,
    TermId,
};

/// Suppression index evidence bound to one immutable image and audience.
pub struct SuppressionSourceRead<'a>(SourceIndexRead<'a>);

purrdf_hash::debug_non_exhaustive!(['a] SuppressionSourceRead<'a> {});

impl<'a> SuppressionSourceRead<'a> {
    /// Read an immutable image and retain admitted suppression indexes.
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
            SourceIndexFamily::Suppression,
        )
        .map(Self)
    }

    /// Read consecutive fragments of an immutable image and retain settled
    /// suppression source evidence for the authenticated audience.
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
            SourceIndexFamily::Suppression,
        )
        .map(Self)
    }

    /// List admitted suppression indexes in file order for the original audience.
    pub fn indexes(&self, audience: &[u8]) -> impl Iterator<Item = SourceIndexEntry> + '_ {
        self.0.indexes(audience)
    }

    /// Select source occurrences of the exact suppression entry, including
    /// residual locations. The caller evaluates entries at those locations
    /// against the requested terms and referent.
    /// Query handles name terms in `fold`. An unavailable claim, missing
    /// term, foreign blank, mismatched audience or exceeded limit returns
    /// a full scan.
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
        fold: &RdfFold,
        probe: Suppression<TermId>,
        payload_limit: u64,
        location_limit: u64,
    ) -> Result<SourcePlan, ReadError> {
        self.0.select(
            index,
            audience,
            payload_limit,
            location_limit,
            |segment, limits| probe_suppression_key(fold, probe, segment, limits),
        )
    }
}
