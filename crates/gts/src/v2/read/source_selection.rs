// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Selection of a source index at exact coordinates in a whole input.

use super::binding_sources::SourceEvidence;
use super::binding_sources::{BindingSourceProbe, SourceIndexRead, SourcePlan};
use crate::v2::sealing::SealingInputs;
use crate::v2::summary::{probe_suppression_key, typed_source_key};
use crate::v2::{
    AdjacencySourceProbe, DictionarySourceProbe, RdfFold, ReadError, ReadLimits, SignatureInputs,
    SourceIndexFamily, SourceQueryTerms, StatementSourceProbe, SummaryClaim, Suppression, TermId,
    TripleComponent, TypedValue,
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

/// A numeric probe could not resolve one of its operands in the selected arena.
#[derive(Debug)]
pub struct SourceProbeError {
    /// Index family whose selection requires a full scan.
    pub family: SourceIndexFamily,
    /// Original arena refusal, including the first unbound handle.
    pub cause: crate::v2::SourceTermsError,
}

impl std::fmt::Display for SourceProbeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?} source probe: {}", self.family, self.cause)
    }
}
thin_rust_error::error_sources!(SourceProbeError, patterns Self {cause,..} => cause,);

impl thin_rust_error::StructuredError for SourceProbeError {
    thin_rust_error::error_visit! {
        @record self { family, cause } => "gts-source-probe" {
            "family" => Record(&self.family), "cause" => Cause(&self.cause),
        }
    }
}

impl thin_rust_error::StructuredError for SourceIndexFamily {
    thin_rust_error::error_visit! {
        Binding => "gts-source-binding" {},
        Statement => "gts-source-statement" {},
        Suppression => "gts-source-suppression" {},
        Adjacency => "gts-source-adjacency" {},
        Dictionary => "gts-source-dictionary" {},
        TypedValue => "gts-source-typed-value" {},
    }
}

impl SourceTermProbe<u64> {
    /// Resolve every handle against the same append-only arena.
    ///
    /// # Errors
    /// Returns the unbound handle and the family requiring a full scan.
    /// A later insertion cannot supply a missing operand retroactively.
    pub fn resolve(
        self,
        terms: &SourceQueryTerms,
    ) -> Result<SourceTermProbe<TermId>, SourceProbeError> {
        use AdjacencySourceProbe as Edge;
        use DictionarySourceProbe as Dict;
        use SourceIndexFamily as Family;

        let failure = |family| move |cause| SourceProbeError { family, cause };
        let handle = |number| terms.handle(number);
        let edge = |number| handle(number).map_err(failure(Family::Adjacency));
        let definition = |number| handle(number).map_err(failure(Family::Dictionary));
        Ok(match self {
            Self::Binding(term) => {
                SourceTermProbe::Binding(handle(term).map_err(failure(Family::Binding))?)
            }
            Self::Statement(probe) => SourceTermProbe::Statement(
                probe.try_map(handle).map_err(failure(Family::Statement))?,
            ),
            Self::Suppression(probe) => SourceTermProbe::Suppression(
                probe
                    .try_map(handle)
                    .map_err(failure(Family::Suppression))?,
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

impl SourceSelectionProbe<'_> {
    /// Source family whose verified postings can answer this test.
    #[must_use]
    pub const fn family(self) -> SourceIndexFamily {
        match self {
            Self::Binding(_) => SourceIndexFamily::Binding,
            Self::Statement(..) => SourceIndexFamily::Statement,
            Self::Suppression(..) => SourceIndexFamily::Suppression,
            Self::Adjacency(..) => SourceIndexFamily::Adjacency,
            Self::Dictionary(..) | Self::DictionaryAncestors(..) => SourceIndexFamily::Dictionary,
            Self::TypedValue(_) => SourceIndexFamily::TypedValue,
            Self::Unbound(family) => family,
        }
    }
}

impl SourceIndexRead<'_> {
    /// Select a source occurrence plan without reopening the image.
    /// The family, position, segment and authenticated audience must all
    /// agree. A missing entry or unbound operand leaves the full scan available.
    /// Check every surviving candidate and residual against the original records.
    ///
    /// # Errors
    /// Returns a native allocation failure at the index position.
    #[expect(clippy::result_large_err, reason = "preserve the native read failure")]
    pub fn select_index(
        &self,
        audience: &[u8],
        request: SourceIndexRequest<'_>,
    ) -> Result<SourceSelection, ReadError> {
        let family = request.probe.family();
        let entry = self
            .entry_at(audience, request.segment, request.position)
            .filter(|entry| entry.index().family == family);
        let plan = match entry {
            Some(entry) => self.probe(entry, request)?,
            None => SourcePlan::FULL_SCAN,
        };
        Ok(SourceSelection {
            segment: request.segment,
            position: request.position,
            family,
            comparison: entry.map(|entry| entry.index().comparison),
            plan,
        })
    }

    #[expect(clippy::result_large_err, reason = "preserve the native read failure")]
    fn probe(
        &self,
        entry: &SourceEvidence<'_>,
        request: SourceIndexRequest<'_>,
    ) -> Result<SourcePlan, ReadError> {
        use SourceSelectionProbe as Probe;
        let payload = request.payload_limit;
        let locations = request.location_limit;
        match request.probe {
            Probe::DictionaryAncestors(fold, slot, term) => {
                self.select_ancestors(entry, fold, (slot, term), payload, locations)
            }
            Probe::Unbound(_) => Ok(SourcePlan::FULL_SCAN),
            Probe::TypedValue(range) => {
                self.select_retained(entry, payload, locations, |_, limits| {
                    Ok(typed_source_key(range, limits))
                })
            }
            Probe::Binding(probe) => {
                self.select_retained(entry, payload, locations, |segment, limits| {
                    probe.key(segment, limits)
                })
            }
            Probe::Statement(fold, probe) => {
                self.select_retained(entry, payload, locations, |segment, limits| {
                    probe.key(fold, segment, limits)
                })
            }
            Probe::Suppression(fold, probe) => {
                self.select_retained(entry, payload, locations, |segment, limits| {
                    probe_suppression_key(fold, probe, segment, limits)
                })
            }
            Probe::Adjacency(fold, probe) => {
                self.select_retained(entry, payload, locations, |segment, limits| {
                    probe.key(fold, segment, limits)
                })
            }
            Probe::Dictionary(fold, probe) => {
                self.select_retained(entry, payload, locations, |segment, limits| {
                    probe.key(fold, segment, limits)
                })
            }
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
    SourceIndexRead::read(
        bytes,
        limits,
        signatures,
        sealing,
        audience,
        request.probe.family(),
    )?
    .select_index(audience, request)
}
