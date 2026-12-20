// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Selection of a source index at exact coordinates in a whole input.

use super::binding_sources::{BindingSourceProbe, SourceIndexRead, SourcePlan};
use crate::v2::sealing::SealingInputs;
use crate::v2::{
    AdjacencySourceProbe, AdjacencySourceRead, BindingSourceRead, DictionarySourceProbe,
    DictionarySourceRead, RdfFold, ReadError, ReadLimits, SignatureInputs, SourceIndexEntry,
    SourceIndexFamily, SourceQueryTerms, StatementSourceProbe, StatementSourceRead, SummaryClaim,
    Suppression, SuppressionSourceRead, TermId, TripleComponent, TypedValue, TypedValueSourceRead,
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

/// An exact term test that can be retained independently of its arena borrow.
/// Resolve numeric handles once when constructing the test.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum SourceTermProbe<T> {
    /// Select the exact binding term, including literals and nested triples.
    Binding(T),
    /// Select statement occurrences.
    Statement(StatementSourceProbe<T>),
    /// Select suppression entries, including unmatched entries.
    Suppression(Suppression<T>),
    /// Select projected edges or empty graph declarations.
    Adjacency(AdjacencySourceProbe<T>),
    /// Select definitions or immediate parents.
    Dictionary(DictionarySourceProbe<T>),
    /// Follow the given component through enclosing triple definitions.
    DictionaryAncestors(TripleComponent, T),
}

impl SourceTermProbe<u64> {
    /// Resolve every handle against the same append-only arena.
    ///
    /// # Errors
    /// Returns the family requiring a full scan if any handle is unbound.
    /// A later insertion cannot supply a missing operand retroactively.
    pub fn resolve(
        self,
        terms: &SourceQueryTerms,
    ) -> Result<SourceTermProbe<TermId>, SourceIndexFamily> {
        use AdjacencySourceProbe as Edge;
        use DictionarySourceProbe as Dict;
        use SourceIndexFamily as Family;

        let handle = |number| terms.handle(number);
        let edge = |number| handle(number).map_err(|_| Family::Adjacency);
        let definition = |number| handle(number).map_err(|_| Family::Dictionary);
        Ok(match self {
            Self::Binding(term) => {
                SourceTermProbe::Binding(handle(term).map_err(|_| Family::Binding)?)
            }
            Self::Statement(probe) => {
                SourceTermProbe::Statement(probe.try_map(handle).map_err(|_| Family::Statement)?)
            }
            Self::Suppression(probe) => SourceTermProbe::Suppression(
                probe.try_map(handle).map_err(|_| Family::Suppression)?,
            ),
            Self::Adjacency(probe) => SourceTermProbe::Adjacency(match probe {
                Edge::Outgoing {
                    graph,
                    predicate,
                    subject,
                } => Edge::Outgoing {
                    graph: graph.map(edge).transpose()?,
                    predicate: edge(predicate)?,
                    subject: edge(subject)?,
                },
                Edge::Incoming {
                    graph,
                    predicate,
                    object,
                } => Edge::Incoming {
                    graph: graph.map(edge).transpose()?,
                    predicate: edge(predicate)?,
                    object: edge(object)?,
                },
                Edge::Predicate { graph, predicate } => Edge::Predicate {
                    graph: graph.map(edge).transpose()?,
                    predicate: edge(predicate)?,
                },
                Edge::EmptyGraph(graph) => Edge::EmptyGraph(edge(graph)?),
            }),
            Self::Dictionary(probe) => SourceTermProbe::Dictionary(match probe {
                Dict::Definition(term) => Dict::Definition(definition(term)?),
                Dict::ParentComponent { slot, term } => Dict::ParentComponent {
                    slot,
                    term: definition(term)?,
                },
            }),
            Self::DictionaryAncestors(slot, term) => {
                SourceTermProbe::DictionaryAncestors(slot, definition(term)?)
            }
        })
    }
}

impl SourceTermProbe<TermId> {
    /// Borrow the same arena used to resolve this probe for one selection.
    #[must_use]
    pub const fn bind(self, terms: &SourceQueryTerms) -> SourceSelectionProbe<'_> {
        let fold = terms.fold();
        match self {
            Self::Binding(term) => {
                SourceSelectionProbe::Binding(BindingSourceProbe::Term { fold, term })
            }
            Self::Statement(probe) => SourceSelectionProbe::Statement(fold, probe),
            Self::Suppression(probe) => SourceSelectionProbe::Suppression(fold, probe),
            Self::Adjacency(probe) => SourceSelectionProbe::Adjacency(fold, probe),
            Self::Dictionary(probe) => SourceSelectionProbe::Dictionary(fold, probe),
            Self::DictionaryAncestors(slot, term) => {
                SourceSelectionProbe::DictionaryAncestors(fold, slot, term)
            }
        }
    }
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
    /// Comparison of the indicated entry, if admitted and consulted.
    pub comparison: Option<SummaryClaim>,
    /// Native selection, including physical locations and signer evidence.
    pub plan: SourcePlan,
}

impl SourceSelection {
    /// Return the P7 finding code and reason for a contradicted source index.
    /// Absent evidence or a probe limit alone produces no finding.
    #[must_use]
    pub const fn finding(&self) -> Option<(u64, u64)> {
        match self.comparison {
            Some(SummaryClaim::Contradicted) => Some(super::report_frame::SOURCE_INDEX_FINDING),
            _ => None,
        }
    }
}

impl SourceIndexRequest<'_> {
    #[expect(clippy::result_large_err, reason = "preserve the native read failure")]
    fn select(
        &self,
        mut indexes: impl Iterator<Item = SourceIndexEntry>,
        select: impl FnOnce(SourceIndexEntry) -> Result<SourcePlan, ReadError>,
    ) -> Result<(SourcePlan, Option<SummaryClaim>), ReadError> {
        match indexes.find(|index| index.segment == self.segment && index.position == self.position)
        {
            Some(index) => Ok((select(index)?, Some(index.comparison))),
            None => Ok((SourcePlan::FULL_SCAN, None)),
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
    let (family, (plan, comparison)) = match request.probe {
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
        SourceSelectionProbe::Unbound(family) => {
            // The test cannot narrow the scan, but the requested read still
            // determines admission, comparison findings and capacity errors.
            let source =
                SourceIndexRead::read(bytes, limits, signatures, sealing, audience, family)?;
            let plan = request.select(source.indexes(audience), |_| Ok(SourcePlan::FULL_SCAN))?;
            (family, plan)
        }
    };
    Ok(SourceSelection {
        segment: request.segment,
        position: request.position,
        family,
        comparison,
        plan,
    })
}
