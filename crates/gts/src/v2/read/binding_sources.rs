// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Selection from settled revision one source indexes.

use core::num::NonZeroUsize;
use std::borrow::Cow;
use std::collections::TryReserveError;

use purrdf_lex::cbor::head;

use super::{FrameSignatures, InitialReadEvidence, SelectionCapture, read_with_observations};
use crate::v2::fields::Fields;
use crate::v2::sealing::SealingInputs;
use crate::v2::summary::{
    SourceKey, authorize_prefixes, binding_referent_key, binding_term_key, external_term_digests,
    source_locations,
};
use crate::v2::{
    DIGEST_LENGTH, RdfFold, ReadError, ReadFailure, ReadGraph, ReadLimits, Referent,
    SignatureInputs, SourceIndexFamily, SummaryClaim, SummaryLaw, TermId, TermKey,
    blob_declaration_key,
};

type Digest = [u8; DIGEST_LENGTH];

/// One admitted directory entry for source occurrences.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SourceIndexEntry {
    /// File-relative segment ordinal.
    pub segment: u64,
    /// Ordinary position of the source index.
    pub position: u64,
    /// First ordinary position covered by the index.
    pub first_frame: u64,
    /// Number of consecutive ordinary positions covered by the index.
    pub frame_count: u64,
    /// Source records indexed by this entry.
    pub family: SourceIndexFamily,
    /// Admitted posting grammar revision.
    pub revision: u64,
    /// Authority the index claims.
    pub law: SummaryLaw,
    /// Settled comparison against the covered source occurrences.
    pub comparison: SummaryClaim,
    /// Effective frame identifier of the index.
    pub identifier: Digest,
}

/// A source directory entry for binding occurrences.
pub type BindingSourceIndex = SourceIndexEntry;

/// A supported test for binding occurrences.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum BindingSourceProbe<'a> {
    /// The term arm of a binding whose term has the supplied GTS IRI text.
    TermIri(&'a str),
    /// A blank term within one segment of this immutable image.
    TermBlank {
        /// Segment ordinal in the image supplied to [`BindingSourceRead::read`].
        segment: u64,
        /// Exact opaque label bytes from that segment.
        label: &'a [u8],
    },
    /// The term arm of a binding by its complete GTS term identity.
    Term {
        /// Query terms, including every component of the requested term.
        fold: &'a RdfFold,
        /// Term handle from this fold. Blank components use segment ordinals
        /// in the image supplied to [`BindingSourceRead::read`].
        term: TermId,
    },
    /// Bindings that name this exact tagged blob, frame or state referent.
    Referent(&'a Referent),
    /// A blob declaration of the supplied unit name.
    Declaration(&'a Digest),
}

/// How the holder may use the returned locations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SourceDecision {
    /// Scan the original records.
    Scan,
    /// Prioritize these locations and scan all others.
    Order,
    /// Scan only these locations within the covered interval for this test.
    Restrict,
}

impl SourceDecision {
    /// Lowercase decision label for host presentations.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Scan => "scan",
            Self::Order => "order",
            Self::Restrict => "restrict",
        }
    }
}

/// Selection over one source index of a completed read.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SourcePlan {
    /// Authority of this plan.
    pub decision: SourceDecision,
    /// First ordinary position in the selected interval.
    pub first_frame: u64,
    /// Number of ordinary positions in the selected interval.
    pub frame_count: u64,
    /// Ascending pairs of ordinary position and zero-based record ordinal.
    pub locations: Vec<[u64; 2]>,
    /// Effective frame identifier of the verified index.
    pub index_id: Option<Digest>,
    /// First authenticated signer covering the entire prefix through the index.
    pub signer: Option<Digest>,
}

/// A selection over one binding source index.
pub type BindingSourcePlan = SourcePlan;

impl SourcePlan {
    pub(super) const FULL_SCAN: Self = Self {
        decision: SourceDecision::Scan,
        first_frame: 0,
        frame_count: 0,
        locations: Vec::new(),
        index_id: None,
        signer: None,
    };
}

/// Binding-source evidence bound to one immutable image and audience.
pub struct BindingSourceRead<'a>(SourceIndexRead<'a>);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::v2) enum SourceFamilies {
    One(SourceIndexFamily),
    Statements,
    All,
}

impl SourceIndexFamily {
    const ALL: [Self; 6] = [
        Self::Binding,
        Self::Statement,
        Self::Suppression,
        Self::Adjacency,
        Self::Dictionary,
        Self::TypedValue,
    ];
}

thin_rust_error::variant_from!(SourceFamilies { One(SourceIndexFamily) });

impl SourceFamilies {
    pub(in crate::v2) fn requested(self, code: u64) -> Option<SourceIndexFamily> {
        match self {
            Self::One(family) => (family as u64 == code).then_some(family),
            Self::Statements | Self::All => SourceIndexFamily::ALL
                .into_iter()
                .find(|family| *family as u64 == code)
                .filter(|family| {
                    self == Self::All
                        || matches!(
                            family,
                            SourceIndexFamily::Statement | SourceIndexFamily::Adjacency
                        )
                }),
        }
    }
}

/// Settled source indexes for repeated probes of one immutable image.
/// Each plan applies only to its family and covered segment interval.
pub struct SourceIndexRead<'a> {
    audience: &'a [u8],
    limits: ReadLimits,
    entries: Vec<SourceEvidence<'a>>,
}

purrdf_hash::debug_non_exhaustive!(['a] SourceIndexRead<'a> {});

purrdf_hash::debug_non_exhaustive!(['a] BindingSourceRead<'a> {});

impl<'a> BindingSourceRead<'a> {
    /// Read an immutable image, retaining its admitted binding source indexes.
    /// The caller authenticates the audience that the opaque label names.
    /// The directory requires completed framing without an interrupted read.
    /// Each entry's usable evidence covers only its verified source interval.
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
            SourceIndexFamily::Binding,
        )
        .map(Self)
    }

    /// Read consecutive fragments of an immutable image and retain settled
    /// binding source evidence for the authenticated audience.
    ///
    /// The forward read applies the second-generation capacity, caller
    /// nesting ceiling and work credits. Only complete framing yields a directory. A lookup uses
    /// the original read's comparison, posting bytes and signature checks.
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
            SourceIndexFamily::Binding,
        )
        .map(Self)
    }

    /// List admitted binding indexes in file order for the original audience.
    pub fn indexes(&self, audience: &[u8]) -> impl Iterator<Item = BindingSourceIndex> + '_ {
        self.0.indexes(audience)
    }

    /// Select matching and residual locations without reading the source bodies
    /// or repeating signature checks. An unavailable claim, mismatched audience
    /// or exceeded limit returns a full scan. The location limit is exact.
    ///
    /// # Errors
    /// Returns an allocation refusal at the index position.
    #[expect(
        clippy::result_large_err,
        reason = "preserve the native allocation failure"
    )]
    pub fn select(
        &self,
        index: BindingSourceIndex,
        audience: &[u8],
        probe: BindingSourceProbe<'_>,
        payload_limit: u64,
        location_limit: u64,
    ) -> Result<BindingSourcePlan, ReadError> {
        self.0.select(
            index,
            audience,
            payload_limit,
            location_limit,
            |segment, limits| probe.key(segment, limits),
        )
    }
}

impl<'a> SourceIndexRead<'a> {
    pub(in crate::v2) const fn from_evidence(
        audience: &'a [u8],
        limits: ReadLimits,
        entries: Vec<SourceEvidence<'a>>,
    ) -> Self {
        Self {
            audience,
            limits,
            entries,
        }
    }

    /// Read all six source families once under the caller's authenticated audience.
    /// The directory retains the verified postings and bounded dictionary parents.
    /// An incomplete read yields no usable directory. Index evidence establishes
    /// neither visibility nor completeness of an RDF projection.
    ///
    /// # Errors
    /// Returns a native whole-read or evidence allocation failure.
    #[expect(clippy::result_large_err, reason = "preserve the native read failure")]
    pub fn prepare(
        bytes: &'a [u8],
        limits: ReadLimits,
        signatures: &SignatureInputs<'_>,
        sealing: Option<&'a SealingInputs>,
        audience: &'a [u8],
    ) -> Result<Self, ReadError> {
        Self::capture(
            bytes,
            limits,
            signatures,
            sealing,
            audience,
            SourceFamilies::All,
        )
    }

    #[expect(
        clippy::result_large_err,
        reason = "preserve the native whole-read failure"
    )]
    pub(super) fn read(
        bytes: &'a [u8],
        limits: ReadLimits,
        signatures: &SignatureInputs<'_>,
        sealing: Option<&'a SealingInputs>,
        audience: &'a [u8],
        family: SourceIndexFamily,
    ) -> Result<Self, ReadError> {
        Self::capture(
            bytes,
            limits,
            signatures,
            sealing,
            audience,
            SourceFamilies::One(family),
        )
    }

    #[expect(
        clippy::result_large_err,
        reason = "preserve the native whole-read failure"
    )]
    fn capture(
        bytes: &'a [u8],
        limits: ReadLimits,
        signatures: &SignatureInputs<'_>,
        sealing: Option<&'a SealingInputs>,
        audience: &'a [u8],
        families: SourceFamilies,
    ) -> Result<Self, ReadError> {
        let observations = InitialReadEvidence {
            selection: SelectionCapture::SourceIndexes(families),
            ..InitialReadEvidence::default()
        };
        let ReadGraph::Second(graph) =
            read_with_observations(bytes, limits, signatures, sealing, observations)?
        else {
            return Ok(Self::from_evidence(audience, limits, Vec::new()));
        };
        let entries = graph
            .source_indexes
            .map_or_else(Vec::new, |(_, entries)| entries);
        Ok(Self::from_evidence(audience, limits, entries))
    }

    pub(super) fn entries(&self) -> &[SourceEvidence<'a>] {
        &self.entries
    }

    pub(super) const fn limits(&self) -> ReadLimits {
        self.limits
    }

    /// List admitted indexes in file order for the original audience.
    pub fn indexes(&self, audience: &[u8]) -> impl Iterator<Item = SourceIndexEntry> + '_ {
        let count = if audience == self.audience {
            self.entries.len()
        } else {
            0
        };
        self.entries.iter().take(count).map(|entry| entry.index)
    }

    pub(super) fn entry(
        &self,
        index: SourceIndexEntry,
        audience: &[u8],
    ) -> Option<&SourceEvidence<'a>> {
        self.entry_at(audience, index.segment, index.position)
            .filter(|entry| entry.index == index)
    }

    pub(super) fn entry_at(
        &self,
        audience: &[u8],
        segment: u64,
        position: u64,
    ) -> Option<&SourceEvidence<'a>> {
        if audience != self.audience {
            return None;
        }
        // Both readers settle one entry per index in physical order.
        let at = self
            .entries
            .binary_search_by_key(&(segment, position), |entry| {
                (entry.index.segment, entry.index.position)
            })
            .ok()?;
        self.entries.get(at)
    }

    #[expect(
        clippy::result_large_err,
        reason = "preserve the native allocation failure"
    )]
    pub(super) fn select<K: Into<SourceKey>>(
        &self,
        index: SourceIndexEntry,
        audience: &[u8],
        payload_limit: u64,
        location_limit: u64,
        key: impl FnOnce(u64, ReadLimits) -> Result<Option<K>, TryReserveError>,
    ) -> Result<SourcePlan, ReadError> {
        let Some(entry) = self.entry(index, audience) else {
            return Ok(SourcePlan::FULL_SCAN);
        };
        self.select_retained(entry, payload_limit, location_limit, key)
    }

    #[expect(
        clippy::result_large_err,
        reason = "preserve the native allocation failure"
    )]
    pub(super) fn select_retained<K: Into<SourceKey>>(
        &self,
        entry: &SourceEvidence<'a>,
        payload_limit: u64,
        location_limit: u64,
        key: impl FnOnce(u64, ReadLimits) -> Result<Option<K>, TryReserveError>,
    ) -> Result<SourcePlan, ReadError> {
        let Some(payload) = entry
            .verified
            .as_deref()
            .filter(|payload| payload.len() as u64 <= payload_limit)
        else {
            return Ok(SourcePlan::FULL_SCAN);
        };
        let Some(key) = key(entry.index.segment, self.limits).map_err(|error| ReadError {
            offset: entry.offset,
            failure: error.into(),
        })?
        else {
            return Ok(SourcePlan::FULL_SCAN);
        };
        let Some(locations) =
            source_locations(payload, key.into(), location_limit).map_err(|error| ReadError {
                offset: entry.offset,
                failure: error.into(),
            })?
        else {
            return Ok(SourcePlan::FULL_SCAN);
        };
        Ok(entry.plan(locations))
    }
}

impl BindingSourceProbe<'_> {
    pub(super) fn key(
        self,
        index_segment: u64,
        limits: ReadLimits,
    ) -> Result<Option<Digest>, TryReserveError> {
        let ceiling = u128::from(limits.second_generation.payload.decoded_bytes_per_frame);
        Ok(match self {
            Self::TermIri(iri) => {
                let len = iri.len() as u64;
                // The external [1, iri] definition followed by ["term", D(iri)].
                let encoded = 42 + head::head_len(len) as u128 + u128::from(len);
                (encoded <= ceiling).then(|| binding_term_key(&TermKey::Iri(iri).digest()))
            }
            Self::TermBlank { segment, label } => {
                let len = label.len() as u64;
                // The borrowed [0, label] definition and ["term", D(blank)].
                let encoded = 42 + head::head_len(len) as u128 + u128::from(len);
                (segment == index_segment && encoded <= ceiling)
                    .then(|| binding_term_key(&TermKey::Blank(label).digest()))
            }
            Self::Term { fold, term } => {
                // ["term", D(term)]
                external_term_digests(fold, [Some(term)], index_segment, limits, 40)?
                    .and_then(|[digest]| digest.as_ref().map(binding_term_key))
            }
            Self::Referent(referent) => {
                // ["ref", [tag, digest]]; a blob also wraps its algorithm
                // and digest in the qualified-name array.
                let encoded = match referent {
                    Referent::Blob(_) => 43,
                    Referent::Frame(_) | Referent::State(_) => 41,
                };
                (encoded <= ceiling).then(|| binding_referent_key(referent))
            }
            Self::Declaration(digest) => {
                // ["decl", [1, digest]].
                (ceiling >= 42).then(|| blob_declaration_key(digest))
            }
        })
    }
}

#[derive(Debug)]
pub(in crate::v2) struct SourceEvidence<'a> {
    index: SourceIndexEntry,
    pub(super) offset: usize,
    pub(super) verified: Option<Cow<'a, [u8]>>,
    signer: Option<Digest>,
    pub(in crate::v2) parents: Option<super::dictionary_sources::RetainedParents>,
}

impl SourceIndexEntry {
    pub(in crate::v2) fn admitted(
        (segment, position, identifier): (u64, u64, Digest),
        family: SourceIndexFamily,
        mut content: Fields<'_>,
        (first_frame, end): (u64, u64),
        comparison: SummaryClaim,
    ) -> Option<Self> {
        content.record(5).ok()?;
        content.uint().ok()?;
        let revision = content.uint().ok()?;
        let law = match content.uint().ok()? {
            1 => SummaryLaw::Candidate,
            2 => SummaryLaw::ExclusionAttested,
            _ => return None,
        };
        Some(Self {
            segment,
            position,
            first_frame,
            frame_count: end - first_frame,
            family,
            revision,
            law,
            comparison,
            identifier,
        })
    }
}

impl<'a> SourceEvidence<'a> {
    pub(super) const fn index(&self) -> SourceIndexEntry {
        self.index
    }

    pub(super) const fn restricts(&self) -> bool {
        self.signer.is_some()
    }

    pub(in crate::v2) const fn new(
        index: SourceIndexEntry,
        offset: usize,
        verified: Option<Cow<'a, [u8]>>,
    ) -> Self {
        Self {
            index,
            offset,
            verified,
            signer: None,
            parents: None,
        }
    }

    pub(super) fn plan(&self, locations: Vec<[u64; 2]>) -> SourcePlan {
        SourcePlan {
            decision: if self.restricts() {
                SourceDecision::Restrict
            } else {
                SourceDecision::Order
            },
            first_frame: self.index.first_frame,
            frame_count: self.index.frame_count,
            locations,
            index_id: Some(self.index.identifier),
            signer: self.signer,
        }
    }
}

pub(in crate::v2) fn authorize(entries: &mut [SourceEvidence<'_>], signatures: &[FrameSignatures]) {
    authorize_prefixes(
        entries
            .iter_mut()
            .filter(|entry| {
                entry.verified.is_some() && entry.index.law == SummaryLaw::ExclusionAttested
            })
            .map(|entry| (entry.index.segment, entry.index.position, &mut entry.signer)),
        signatures,
    );
}

// The supplier's selection requests carry the term digests after substitution.
// Keep this representation internal. Public probes start with admitted terms.
#[cfg(test)]
impl SourceIndexRead<'_> {
    pub(in crate::v2) fn admitted_items(&self) -> impl Iterator<Item = (u64, bool)> + '_ {
        self.entries
            .iter()
            .map(|e| (e.index.position + 1, e.verified.is_some()))
    }

    pub(in crate::v2) fn probe_key(
        &self,
        audience: &[u8],
        family: SourceIndexFamily,
        item: u64,
        payload_limit: u64,
        location_limit: u64,
        key: SourceKey,
    ) -> SourcePlan {
        let index = self
            .entries
            .iter()
            .find(|e| e.index.position + 1 == item && e.index.family == family)
            .expect("admitted index")
            .index;
        self.select(index, audience, payload_limit, location_limit, |_, _| {
            Ok(Some(key))
        })
        .unwrap()
    }
}
