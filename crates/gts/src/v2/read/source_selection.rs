// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Selection of a source index at exact coordinates in a whole input.

use super::binding_sources::{BindingSourceProbe, SourceIndexRead, SourcePlan};
use crate::v2::sealing::SealingInputs;
use crate::v2::summary::typed_source_key;
use crate::v2::{ReadError, ReadLimits, SignatureInputs, SourceIndexFamily, TypedValue};

/// A binding or typed value source test.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum SourceSelectionProbe<'a> {
    /// A binding or blob declaration test.
    Binding(BindingSourceProbe<'a>),
    /// Inclusive endpoints of a single typed value kind.
    TypedValue([TypedValue<'a>; 2]),
}

/// A source test at one index position in one immutable input.
#[derive(Clone, Copy, Debug)]
pub struct SourceIndexRequest<'a> {
    /// File-relative segment ordinal.
    pub segment: u64,
    /// Ordinary position of the source index within its segment.
    pub position: u64,
    /// The test and source family.
    pub probe: SourceSelectionProbe<'a>,
    /// Maximum bytes of posting payload to examine.
    pub payload_limit: u64,
    /// Maximum distinct physical locations to return.
    pub location_limit: u64,
}

/// The located source plan and the coordinates and family of the request.
#[derive(Debug)]
#[non_exhaustive]
pub struct SourceSelection {
    /// Requested file-relative segment ordinal.
    pub segment: u64,
    /// Requested ordinary source index position.
    pub position: u64,
    /// Requested source family.
    pub family: SourceIndexFamily,
    /// Native selection, including physical locations and signer evidence.
    pub plan: SourcePlan,
}

/// Read an immutable image and select one admitted source index.
///
/// The caller authenticates the audience that the opaque label names.
/// Use the plan only for this image, probe, audience, trust and limit inputs.
/// Missing or unavailable index evidence yields a full scan. The caller
/// verifies surviving records, including residuals and octet candidates.
///
/// # Errors
/// Returns the underlying whole-read or allocation failure.
#[expect(clippy::result_large_err, reason = "preserve the native read failure")]
pub fn select_source_index(
    bytes: &[u8],
    limits: ReadLimits,
    signatures: &SignatureInputs<'_>,
    sealing: Option<&SealingInputs>,
    audience: &[u8],
    request: SourceIndexRequest<'_>,
) -> Result<SourceSelection, ReadError> {
    let family = match request.probe {
        SourceSelectionProbe::Binding(_) => SourceIndexFamily::Binding,
        SourceSelectionProbe::TypedValue(_) => SourceIndexFamily::TypedValue,
    };
    let sources = SourceIndexRead::read(bytes, limits, signatures, sealing, audience, family)?;
    let index = sources
        .indexes(audience)
        .find(|index| index.segment == request.segment && index.position == request.position);
    let plan = match index {
        Some(index) => sources.select(
            index,
            audience,
            request.payload_limit,
            request.location_limit,
            |segment, limits| match request.probe {
                SourceSelectionProbe::Binding(probe) => {
                    probe.key(segment, limits).map(|key| key.map(Into::into))
                }
                SourceSelectionProbe::TypedValue(range) => Ok(typed_source_key(range, limits)),
            },
        )?,
        None => SourcePlan::FULL_SCAN,
    };
    Ok(SourceSelection {
        segment: request.segment,
        position: request.position,
        family,
        plan,
    })
}
