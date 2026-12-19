// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Selection over adjacency source occurrences.

use core::num::NonZeroUsize;

use std::collections::TryReserveError;

use super::binding_sources::{SourceIndexEntry, SourceIndexRead, SourcePlan};
use crate::v2::sealing::SealingInputs;
use crate::v2::summary::{AdjacencyKey, external_term_digests};
use crate::v2::{
    DIGEST_LENGTH, RdfFold, ReadError, ReadFailure, ReadLimits, SignatureInputs, SourceIndexFamily,
    Term, TermId,
};

/// One revision one adjacency test over term handles from the supplied fold.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum AdjacencySourceProbe {
    /// Edges whose projected subject and predicate match in one graph.
    Outgoing {
        /// The named graph or the default graph when absent.
        graph: Option<TermId>,
        /// The predicate IRI.
        predicate: TermId,
        /// The subject IRI or scoped blank.
        subject: TermId,
    },
    /// Edges whose projected predicate and object match in one graph.
    Incoming {
        /// The named graph or the default graph when absent.
        graph: Option<TermId>,
        /// The predicate IRI.
        predicate: TermId,
        /// The object term.
        object: TermId,
    },
    /// Edges with the specified predicate in one graph.
    Predicate {
        /// The named graph or the default graph when absent.
        graph: Option<TermId>,
        /// The predicate IRI.
        predicate: TermId,
    },
    /// Explicit declarations of the given empty named graph.
    EmptyGraph(TermId),
}

/// Adjacency index evidence bound to one immutable image and audience.
pub struct AdjacencySourceRead<'a>(SourceIndexRead<'a>);

purrdf_hash::debug_non_exhaustive!(['a] AdjacencySourceRead<'a> {});

impl<'a> AdjacencySourceRead<'a> {
    /// Read an immutable image and retain admitted adjacency indexes.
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
            SourceIndexFamily::Adjacency,
        )
        .map(Self)
    }

    /// Read consecutive fragments of an immutable image and retain settled
    /// adjacency source evidence for the authenticated audience.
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
            SourceIndexFamily::Adjacency,
        )
        .map(Self)
    }

    /// List admitted adjacency indexes in file order for the original audience.
    pub fn indexes(&self, audience: &[u8]) -> impl Iterator<Item = SourceIndexEntry> + '_ {
        self.0.indexes(audience)
    }

    /// Select matching and residual source locations. Use the decision to
    /// choose where to scan and check actual terms at those locations.
    /// Blank terms use segment ordinals in the image supplied to [`Self::read`].
    /// A missing or invalid term, foreign blank, unavailable claim, mismatched
    /// audience or exceeded limit returns a full scan.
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
        probe: AdjacencySourceProbe,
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

impl AdjacencySourceProbe {
    fn key(
        self,
        fold: &RdfFold,
        segment: u64,
        limits: ReadLimits,
    ) -> Result<Option<[u8; DIGEST_LENGTH]>, TryReserveError> {
        let resource = |id| matches!(fold.term(id), Some(Term::Iri(_) | Term::Blank { .. }));
        let (graph, predicate, edge, default_tuple_bytes) = match self {
            Self::Outgoing {
                graph,
                predicate,
                subject,
            } if resource(subject) => (graph, Some(predicate), Some(subject), 74),
            Self::Outgoing { .. } => return Ok(None),
            Self::Incoming {
                graph,
                predicate,
                object,
            } => (graph, Some(predicate), Some(object), 73),
            Self::Predicate { graph, predicate } => (graph, Some(predicate), None, 41),
            Self::EmptyGraph(graph) => (Some(graph), None, None, 8),
        };
        if graph.is_some_and(|id| !resource(id))
            || predicate.is_some_and(|id| !matches!(fold.term(id), Some(Term::Iri(_))))
        {
            return Ok(None);
        }
        // The default graph's empty byte string takes one byte. A named
        // graph's digest takes 34 bytes, including its byte-string header.
        let tuple_bytes = default_tuple_bytes + if graph.is_some() { 33 } else { 0 };
        let Some([graph, predicate, edge]) =
            external_term_digests(fold, [graph, predicate, edge], segment, limits, tuple_bytes)?
        else {
            return Ok(None);
        };
        let graph_bytes = graph
            .as_ref()
            .map_or(&[][..], <[u8; DIGEST_LENGTH]>::as_slice);
        let key = match (self, predicate.as_ref(), edge.as_ref(), graph.as_ref()) {
            (Self::Outgoing { .. }, Some(predicate), Some(subject), _) => {
                AdjacencyKey::Outgoing(graph_bytes, predicate, subject)
            }
            (Self::Incoming { .. }, Some(predicate), Some(object), _) => {
                AdjacencyKey::Incoming(graph_bytes, predicate, object)
            }
            (Self::Predicate { .. }, Some(predicate), _, _) => {
                AdjacencyKey::Predicate(graph_bytes, predicate)
            }
            (Self::EmptyGraph(_), _, _, Some(graph)) => AdjacencyKey::EmptyGraph(graph),
            _ => return Ok(None),
        };
        Ok(Some(key.digest()))
    }
}
