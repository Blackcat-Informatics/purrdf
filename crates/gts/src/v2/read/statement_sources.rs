// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Selection over statement source occurrences.

use core::num::NonZeroUsize;

use std::collections::TryReserveError;

use super::binding_sources::{SourceIndexEntry, SourceIndexRead, SourcePlan};
use crate::v2::sealing::SealingInputs;
use crate::v2::summary::{StatementKey, external_term_digests};
use crate::v2::{
    DIGEST_LENGTH, RdfFold, ReadError, ReadFailure, ReadLimits, SignatureInputs, SourceIndexFamily,
    Term, TermId,
};

/// The immediate slot of a quoted triple.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TripleComponent {
    /// The subject slot.
    Subject = 0,
    /// The predicate slot.
    Predicate = 1,
    /// The object slot.
    Object = 2,
}

/// The immediate slot tested by a statement source probe.
pub type StatementComponent = TripleComponent;

impl TripleComponent {
    /// Convert a GTS immediate component slot to its RDF position.
    #[must_use]
    pub const fn from_slot(slot: u64) -> Option<Self> {
        match slot {
            0 => Some(Self::Subject),
            1 => Some(Self::Predicate),
            2 => Some(Self::Object),
            _ => None,
        }
    }

    pub(super) fn admits(self, term: Option<&Term<'_>>) -> bool {
        match self {
            Self::Subject => matches!(term, Some(Term::Iri(_) | Term::Blank { .. })),
            Self::Predicate => matches!(term, Some(Term::Iri(_))),
            Self::Object => term.is_some(),
        }
    }
}

/// One revision one statement test over term handles from the supplied fold.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum StatementSourceProbe<T = TermId> {
    /// Reifier of a quoted triple or annotation in the indicated graph.
    Reifier {
        /// The IRI or scoped blank that names the reifier.
        reifier: T,
        /// The named graph or the default graph when absent.
        graph: Option<T>,
    },
    /// The complete quoted triple from a reifier binding.
    Target(T),
    /// One immediate component of the quoted triple in a reifier binding.
    Component {
        /// Which slot of the quoted triple to test.
        slot: StatementComponent,
        /// The term from the query fold.
        term: T,
    },
    /// The predicate of an annotation.
    AnnotationPredicate(T),
    /// The object of an annotation.
    AnnotationObject(T),
}

impl<T> StatementSourceProbe<T> {
    /// Resolve the probe's operands without changing its test or graph scope.
    ///
    /// # Errors
    /// Returns the caller's first operand-resolution error.
    pub fn try_map<U, E>(
        self,
        mut term_id: impl FnMut(T) -> Result<U, E>,
    ) -> Result<StatementSourceProbe<U>, E> {
        Ok(match self {
            Self::Reifier { reifier, graph } => StatementSourceProbe::Reifier {
                reifier: term_id(reifier)?,
                graph: graph.map(term_id).transpose()?,
            },
            Self::Target(term) => StatementSourceProbe::Target(term_id(term)?),
            Self::Component { slot, term } => StatementSourceProbe::Component {
                slot,
                term: term_id(term)?,
            },
            Self::AnnotationPredicate(term) => {
                StatementSourceProbe::AnnotationPredicate(term_id(term)?)
            }
            Self::AnnotationObject(term) => StatementSourceProbe::AnnotationObject(term_id(term)?),
        })
    }
}

/// Statement index evidence bound to one immutable image and audience.
pub struct StatementSourceRead<'a>(pub(super) SourceIndexRead<'a>);

purrdf_hash::debug_non_exhaustive!(['a] StatementSourceRead<'a> {});

impl<'a> StatementSourceRead<'a> {
    /// Read an immutable image and retain admitted statement indexes.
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
            SourceIndexFamily::Statement,
        )
        .map(Self)
    }

    /// Read consecutive fragments of an immutable image and retain settled
    /// statement source evidence for the authenticated audience.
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
            SourceIndexFamily::Statement,
        )
        .map(Self)
    }

    /// List admitted statement indexes in file order for the original audience.
    pub fn indexes(&self, audience: &[u8]) -> impl Iterator<Item = SourceIndexEntry> + '_ {
        self.0.indexes(audience)
    }

    /// Select matching and residual locations. Use the returned decision to
    /// decide where to scan and compare actual statement terms at those locations.
    /// Blank components use segment ordinals in the image supplied to [`Self::read`].
    /// A missing term, invalid slot or scope, unavailable claim, mismatched
    /// audience, or exceeded byte or location limit returns a full scan.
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
        probe: StatementSourceProbe,
        payload_limit: u64,
        location_limit: u64,
    ) -> Result<SourcePlan, ReadError> {
        self.0.select(
            index,
            audience,
            payload_limit,
            location_limit,
            |segment, limits| probe.key(fold, segment, limits),
        )
    }
}

impl StatementSourceProbe {
    pub(super) fn key(
        self,
        fold: &RdfFold,
        segment: u64,
        limits: ReadLimits,
    ) -> Result<Option<[u8; DIGEST_LENGTH]>, TryReserveError> {
        let resource = |id| matches!(fold.term(id), Some(Term::Iri(_) | Term::Blank { .. }));
        let iri = |id| matches!(fold.term(id), Some(Term::Iri(_)));
        let (term, graph, tuple_bytes) = match self {
            // ["r", G, D(reifier)]
            Self::Reifier { reifier, graph } if resource(reifier) && graph.is_none_or(resource) => {
                (reifier, graph, if graph.is_some() { 71 } else { 38 })
            }
            // ["target", D(triple)]
            Self::Target(term) if matches!(fold.term(term), Some(Term::Triple(_))) => {
                (term, None, 42)
            }
            // ["part", slot, D(term)]
            Self::Component { slot, term } if slot.admits(fold.term(term)) => (term, None, 41),
            // ["ap", D(predicate)] or ["ao", D(object)]
            Self::AnnotationPredicate(term) if iri(term) => (term, None, 38),
            Self::AnnotationObject(term) => (term, None, 38),
            _ => return Ok(None),
        };
        let Some([Some(term), graph]) =
            external_term_digests(fold, [Some(term), graph], segment, limits, tuple_bytes)?
        else {
            return Ok(None);
        };
        let graph = graph
            .as_ref()
            .map_or(&[][..], <[u8; DIGEST_LENGTH]>::as_slice);
        let key = match self {
            Self::Reifier { .. } => StatementKey::Reifier(graph, &term),
            Self::Target(_) => StatementKey::Target(&term),
            Self::Component { slot, .. } => StatementKey::Component(slot as u64, &term),
            Self::AnnotationPredicate(_) => StatementKey::AnnotationPredicate(&term),
            Self::AnnotationObject(_) => StatementKey::AnnotationObject(&term),
        };
        Ok(Some(key.digest()))
    }
}
