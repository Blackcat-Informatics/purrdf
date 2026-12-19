// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Selection of a source index at exact coordinates in a whole input.

use super::binding_sources::{BindingSourceProbe, SourcePlan};
use crate::v2::sealing::SealingInputs;
use crate::v2::{
    AdjacencySourceProbe, AdjacencySourceRead, BindingSourceRead, DictionarySourceProbe,
    DictionarySourceRead, RdfFold, ReadError, ReadLimits, SignatureInputs, SourceIndexEntry,
    SourceIndexFamily, StatementSourceProbe, StatementSourceRead, Suppression,
    SuppressionSourceRead, TermId, TripleComponent, TypedValue, TypedValueSourceRead,
};

/// A source test over exact caller operands.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum SourceSelectionProbe<'a> {
    /// A binding or blob declaration test.
    Binding(BindingSourceProbe<'a>),
    /// A statement occurrence and the fold that owns its operands.
    Statement(&'a RdfFold, StatementSourceProbe),
    /// A suppression occurrence and the fold that owns its operands.
    Suppression(&'a RdfFold, Suppression<TermId>),
    /// An adjacency occurrence and the fold that owns its operands.
    Adjacency(&'a RdfFold, AdjacencySourceProbe),
    /// A dictionary definition or immediate parent and its operand fold.
    Dictionary(&'a RdfFold, DictionarySourceProbe),
    /// A composed dictionary ancestor test over an original component term.
    DictionaryAncestors(&'a RdfFold, TripleComponent, TermId),
    /// Inclusive endpoints of a single typed value kind.
    TypedValue([TypedValue<'a>; 2]),
    /// An unbound host operand with a known source family. Returns a full scan.
    Unbound(SourceIndexFamily),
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

impl SourceIndexRequest<'_> {
    #[expect(clippy::result_large_err, reason = "preserve the native read failure")]
    fn select(
        &self,
        mut indexes: impl Iterator<Item = SourceIndexEntry>,
        select: impl FnOnce(SourceIndexEntry) -> Result<SourcePlan, ReadError>,
    ) -> Result<SourcePlan, ReadError> {
        match indexes.find(|index| index.segment == self.segment && index.position == self.position)
        {
            Some(index) => select(index),
            None => Ok(SourcePlan::FULL_SCAN),
        }
    }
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
    let payload = request.payload_limit;
    let locations = request.location_limit;
    let (family, plan) = match request.probe {
        SourceSelectionProbe::Binding(probe) => {
            let source = BindingSourceRead::read(bytes, limits, signatures, sealing, audience)?;
            let plan = request.select(source.indexes(audience), |entry| {
                source.select(entry, audience, probe, payload, locations)
            })?;
            (SourceIndexFamily::Binding, plan)
        }
        SourceSelectionProbe::Statement(fold, probe) => {
            let source = StatementSourceRead::read(bytes, limits, signatures, sealing, audience)?;
            let plan = request.select(source.indexes(audience), |entry| {
                source.select(entry, audience, fold, probe, payload, locations)
            })?;
            (SourceIndexFamily::Statement, plan)
        }
        SourceSelectionProbe::Suppression(fold, probe) => {
            let source = SuppressionSourceRead::read(bytes, limits, signatures, sealing, audience)?;
            let plan = request.select(source.indexes(audience), |entry| {
                source.select(entry, audience, fold, probe, payload, locations)
            })?;
            (SourceIndexFamily::Suppression, plan)
        }
        SourceSelectionProbe::Adjacency(fold, probe) => {
            let source = AdjacencySourceRead::read(bytes, limits, signatures, sealing, audience)?;
            let plan = request.select(source.indexes(audience), |entry| {
                source.select(entry, audience, fold, probe, payload, locations)
            })?;
            (SourceIndexFamily::Adjacency, plan)
        }
        SourceSelectionProbe::Dictionary(fold, probe) => {
            let source = DictionarySourceRead::read(bytes, limits, signatures, sealing, audience)?;
            let plan = request.select(source.indexes(audience), |entry| {
                source.select(entry, audience, fold, probe, payload, locations)
            })?;
            (SourceIndexFamily::Dictionary, plan)
        }
        SourceSelectionProbe::DictionaryAncestors(fold, slot, term) => {
            let source = DictionarySourceRead::read(bytes, limits, signatures, sealing, audience)?;
            let plan = request.select(source.indexes(audience), |entry| {
                source.select_ancestors(entry, audience, fold, (slot, term), payload, locations)
            })?;
            (SourceIndexFamily::Dictionary, plan)
        }
        SourceSelectionProbe::TypedValue(range) => {
            let source = TypedValueSourceRead::read(bytes, limits, signatures, sealing, audience)?;
            let plan = request.select(source.indexes(audience), |entry| {
                source.select(entry, audience, range, payload, locations)
            })?;
            (SourceIndexFamily::TypedValue, plan)
        }
        SourceSelectionProbe::Unbound(family) => (family, SourcePlan::FULL_SCAN),
    };
    Ok(SourceSelection {
        segment: request.segment,
        position: request.position,
        family,
        plan,
    })
}
