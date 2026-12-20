// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Selection over dictionary source occurrences.

use core::num::NonZeroUsize;
use std::collections::TryReserveError;

use super::binding_sources::{SourceIndexEntry, SourceIndexRead, SourcePlan};
use crate::v2::sealing::SealingInputs;
use crate::v2::summary::{component_source_key, definition_source_key, external_term_digests};
use crate::v2::{
    DIGEST_LENGTH, RdfFold, ReadError, ReadFailure, ReadLimits, SignatureInputs, SourceIndexFamily,
    TermId, TripleComponent,
};

mod parents;
pub(in crate::v2) use parents::ForwardParents;
use parents::{ParentTerms, ParentWalk};

/// One revision one dictionary test over handles from the supplied term fold.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum DictionarySourceProbe<T = TermId> {
    /// Physical definitions of the supplied exact term.
    Definition(T),
    /// Triple definitions with the supplied term in the indicated immediate slot.
    ParentComponent {
        /// The slot of the parent triple to test.
        slot: TripleComponent,
        /// The component term in the caller's fold.
        term: T,
    },
}

/// Dictionary index evidence bound to one immutable image and audience.
pub struct DictionarySourceRead<'a> {
    sources: SourceIndexRead<'a>,
    parent_terms: Option<ParentTerms>,
}

purrdf_hash::debug_non_exhaustive!(['a] DictionarySourceRead<'a> {});

impl<'a> DictionarySourceRead<'a> {
    /// Read an immutable image and retain admitted dictionary indexes.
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
        let (sources, fold) = SourceIndexRead::capture(
            bytes,
            limits,
            signatures,
            sealing,
            audience,
            SourceIndexFamily::Dictionary,
        )?;
        let parent_terms = if let Some(fold) = fold {
            parents::retain(
                fold,
                sources.entries(),
                limits.second_generation.payload.decoded_bytes_per_read,
            )
            .map_err(|error| ReadError {
                offset: sources.entries().first().map_or(0, |entry| entry.offset),
                failure: error.into(),
            })?
        } else {
            None
        };
        Ok(Self {
            sources,
            parent_terms,
        })
    }

    /// Read consecutive fragments of an immutable image and retain settled
    /// dictionary source evidence for the authenticated audience.
    ///
    /// The forward read applies the second-generation capacity, caller
    /// nesting ceiling and work credits. Only complete framing yields a directory. The settled parent
    /// evidence and each candidate under comparison have separate logical
    /// bounds, both set by the read's decoded byte limit. A candidate that
    /// exceeds the available settled bound still supports direct probes with
    /// verified postings.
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
        let sources = crate::v2::forward::selection::read_source_indexes(
            bytes,
            fragment_bytes,
            limits,
            signatures,
            sealing,
            audience,
            SourceIndexFamily::Dictionary,
        )?;
        Ok(Self {
            sources,
            parent_terms: None,
        })
    }

    /// List admitted dictionary indexes in file order for the original audience.
    pub fn indexes(&self, audience: &[u8]) -> impl Iterator<Item = SourceIndexEntry> + '_ {
        self.sources.indexes(audience)
    }

    /// Select matching and residual physical definitions. A definition hit
    /// supplies the location to test for exact term identity. Row uses require
    /// their own evidence. Blank terms use segment ordinals in the image
    /// supplied to [`Self::read`].
    /// An unavailable claim, unbound component, invalid slot, foreign blank,
    /// mismatched audience or exceeded limit returns a full scan.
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
        probe: DictionarySourceProbe,
        payload_limit: u64,
        location_limit: u64,
    ) -> Result<SourcePlan, ReadError> {
        self.sources.select(
            index,
            audience,
            payload_limit,
            location_limit,
            |segment, limits| probe.key(fold, segment, limits),
        )
    }

    /// Select the physical ancestors of a component within one verified
    /// dictionary index. Start at the supplied slot and follow each matching
    /// triple through the object slot of its parents. Every matching alias
    /// remains eligible. A definition location supplies no evidence of row use.
    ///
    /// The payload limit counts the complete payload on every lookup. The
    /// location limit covers the distinct result across the walk, as well as
    /// the candidates examined on each step. A missing or residual parent,
    /// an invalid query, or an exceeded limit returns a full scan.
    ///
    /// # Errors
    /// Returns an allocation refusal at the index position.
    #[expect(
        clippy::result_large_err,
        reason = "preserve the native allocation failure"
    )]
    pub fn select_ancestors(
        &self,
        index: SourceIndexEntry,
        audience: &[u8],
        fold: &RdfFold,
        component: (TripleComponent, TermId),
        payload_limit: u64,
        location_limit: u64,
    ) -> Result<SourcePlan, ReadError> {
        let Some(entry) = self.sources.entry(index, audience) else {
            return Ok(SourcePlan::FULL_SCAN);
        };
        let parents = entry
            .forward_parents
            .as_ref()
            .map(ForwardParents::evidence)
            .or_else(|| entry.parents.as_deref().zip(self.parent_terms.as_ref()));
        let (Some((definitions, terms)), Some(payload)) = (
            parents,
            entry
                .verified
                .as_deref()
                .filter(|payload| payload.len() as u64 <= payload_limit),
        ) else {
            return Ok(SourcePlan::FULL_SCAN);
        };
        let allocation = |error: TryReserveError| ReadError {
            offset: entry.offset,
            failure: error.into(),
        };
        let (slot, term) = component;
        let Some(key) = (DictionarySourceProbe::ParentComponent { slot, term })
            .key(fold, index.segment, self.sources.limits())
            .map_err(allocation)?
        else {
            return Ok(SourcePlan::FULL_SCAN);
        };
        let walk = ParentWalk {
            terms,
            definitions,
            payload,
            payload_limit,
            location_limit,
        };
        let Some(locations) = walk.select(fold, component, key).map_err(allocation)? else {
            return Ok(SourcePlan::FULL_SCAN);
        };
        Ok(entry.plan(locations))
    }
}

impl DictionarySourceProbe {
    fn key(
        self,
        fold: &RdfFold,
        segment: u64,
        limits: ReadLimits,
    ) -> Result<Option<[u8; DIGEST_LENGTH]>, TryReserveError> {
        let (term, tuple_bytes) = match self {
            // ["def", D(term)]
            Self::Definition(term) => (term, 39),
            // ["part", slot, D(component)]
            Self::ParentComponent { slot, term } if slot.admits(fold.term(term)) => (term, 41),
            Self::ParentComponent { .. } => return Ok(None),
        };
        let Some([Some(digest)]) =
            external_term_digests(fold, [Some(term)], segment, limits, tuple_bytes)?
        else {
            return Ok(None);
        };
        let key = match self {
            Self::Definition(_) => definition_source_key(&digest),
            Self::ParentComponent { slot, .. } => component_source_key(slot as u64, &digest),
        };
        Ok(Some(key))
    }
}
