// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Explicit canonical identities. A dataset restriction cannot establish
//! which source grammar produced the data.

use super::{
    CANON_PRESENTATION_FLAT_ASSERTION_VERSION, CANON_PRESENTATION_OVERLAY_VERSION,
    CANON_PROFILE_ID, CANON_PROFILE_VERSION, CanonError, CanonHash, CanonOutput, CanonPresentation,
    CanonScope, CanonState, CanonicalizationControl, Canonicalized, RdfDataset, SearchRequest,
    TermRef,
};
use purrdf_hash::{hex::Digest32, sha2::Sha256};

/// Information outside the domain of an RDF 1.1 canonical N-Quads attestation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rdfc10Refusal {
    /// An explicit reifier binding.
    Reifier,
    /// A statement-layer annotation.
    Annotation,
    /// A triple used as an RDF term.
    TripleTerm,
    /// A literal with base direction.
    Direction,
    /// N-Quads would erase a named graph declaration.
    EmptyGraph,
}

impl Rdfc10Refusal {
    /// Stable refusal code.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Reifier => "reifier",
            Self::Annotation => "annotation",
            Self::TripleTerm => "triple-term",
            Self::Direction => "direction",
            Self::EmptyGraph => "empty-graph",
        }
    }
}

/// Failure before a canonical identity can be issued or compared.
#[derive(Debug)]
pub enum AttestationError {
    /// The source dataset exceeds the selected algorithm's domain.
    Domain(Rdfc10Refusal),
    /// The canonicalizer's original operational or semantic error.
    Canon(CanonError),
    /// The recorded algorithm or presentation cannot be reproduced.
    Version {
        /// Selected algorithm identifier.
        algorithm: &'static str,
        /// Recorded algorithm version.
        version: u64,
        /// Recorded presentation version.
        presentation: u32,
    },
}

thin_rust_error::variant_from!(AttestationError { Canon(CanonError), Domain(Rdfc10Refusal) });

impl std::fmt::Display for AttestationError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Domain(reason) => write!(out, "RDFC-1.0 cannot attest {}", reason.code()),
            Self::Canon(error) => error.fmt(out),
            Self::Version {
                algorithm,
                version,
                presentation,
            } => write!(
                out,
                "unsupported {algorithm} version {version} presentation {presentation}"
            ),
        }
    }
}

impl std::error::Error for AttestationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Canon(cause) => Some(cause),
            _ => None,
        }
    }
}

impl thin_rust_error::StructuredError for AttestationError {
    thin_rust_error::error_visit! {
        Domain(reason) => "rdfc10-domain" { "reason" => Code(reason.code()) },
        Canon(cause) => "attestation-canon" { "cause" => Cause(cause) },
        Version {algorithm, version, presentation} => "attestation-version" {
            "algorithm" => Code(algorithm),
            "version" => Unsigned(u128::from(*version)),
            "presentation" => Unsigned(u128::from(*presentation)),
        },
    }
}

/// Digest applied to the final canonical N-Quads bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DocumentHash {
    /// SHA-256.
    Sha256,
    /// Unkeyed BLAKE3 with 256 bits of output.
    Blake3,
}

/// Complete algorithm parameters, independent of the current canonical default.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttestationAlgorithm {
    /// Standard RDFC-1.0 over ordinary RDF 1.1 quads.
    Rdfc10 {
        /// Hash used for blank-node labelling.
        hash: CanonHash,
        /// Hash of the final canonical N-Quads.
        digest: DocumentHash,
    },
    /// PurRDF's extended RDFC profile.
    Rdfc12 {
        /// Hash used for blank-node labelling.
        hash: CanonHash,
        /// Statement-layer rendering.
        presentation: CanonPresentation,
        /// Hash of the final canonical N-Quads.
        digest: DocumentHash,
    },
    /// Domain-separated BLAKE3-256 over the complete canonical line sequence.
    NestedRefinement,
}

impl AttestationAlgorithm {
    /// Persistent algorithm identifier.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Rdfc10 { .. } => "RDFC-1.0",
            Self::Rdfc12 { .. } => CANON_PROFILE_ID,
            Self::NestedRefinement => crate::CANON_LABELLING_NAME,
        }
    }

    const fn versions(self) -> (u64, u32) {
        match self {
            Self::Rdfc10 { .. } => (1, 1),
            Self::Rdfc12 { presentation, .. } => (
                CANON_PROFILE_VERSION as u64,
                match presentation {
                    CanonPresentation::FlatAssertion => CANON_PRESENTATION_FLAT_ASSERTION_VERSION,
                    CanonPresentation::Overlay => CANON_PRESENTATION_OVERLAY_VERSION,
                },
            ),
            Self::NestedRefinement => (
                crate::CANON_LABELLING_VERSION,
                crate::CANON_PRESENTATION_LINES_VERSION,
            ),
        }
    }
}

/// A reproducible digest record. Store every field, including both hash
/// choices when the canonical representation is a text document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CanonicalAttestation {
    /// Algorithm, presentation and applicable hash parameters.
    pub algorithm: AttestationAlgorithm,
    /// Algorithm revision.
    pub algorithm_version: u64,
    /// Presentation revision.
    pub presentation_version: u32,
    /// Exact 256-bit identity under those parameters.
    pub digest: Digest32,
}

impl CanonicalAttestation {
    /// Compute a record using only the selected profile.
    ///
    /// # Errors
    /// Returns any domain, work, cancellation or storage refusal.
    pub fn issue(
        dataset: &RdfDataset,
        algorithm: AttestationAlgorithm,
        control: &mut CanonicalizationControl<'_>,
    ) -> Result<Self, AttestationError> {
        let (algorithm_version, presentation_version) = algorithm.versions();
        let digest = match algorithm {
            AttestationAlgorithm::NestedRefinement => {
                crate::try_canonical_digest_view(dataset, control)?
            }
            AttestationAlgorithm::Rdfc10 { hash, digest } => {
                let output = match digest {
                    DocumentHash::Sha256 => CanonOutput::Sha256Digest,
                    DocumentHash::Blake3 => CanonOutput::Blake3Digest,
                };
                let bytes = strict(dataset, hash, control, output, |state| match digest {
                    DocumentHash::Sha256 => state.digest_fallible(Sha256::new()),
                    DocumentHash::Blake3 => {
                        state.digest_fallible(purrdf_hash::blake3::Hasher::new())
                    }
                })?;
                Digest32::new(bytes)
            }
            AttestationAlgorithm::Rdfc12 {
                hash,
                presentation,
                digest,
            } => {
                let bytes = match (presentation, digest) {
                    (CanonPresentation::Overlay, DocumentHash::Sha256) => {
                        *super::try_canonical_sha256_view(dataset, hash, control)?.as_bytes()
                    }
                    (CanonPresentation::Overlay, DocumentHash::Blake3) => {
                        super::try_canonical_blake3_view(dataset, hash, control)?
                    }
                    (CanonPresentation::FlatAssertion, DocumentHash::Sha256) => {
                        *super::try_flat_digest_view(dataset, hash, control)
                            .map_err(frozen)?
                            .as_bytes()
                    }
                    (CanonPresentation::FlatAssertion, DocumentHash::Blake3) => {
                        super::try_flat_blake3_view(dataset, hash, control).map_err(frozen)?
                    }
                };
                Digest32::new(bytes)
            }
        };
        Ok(Self {
            algorithm,
            algorithm_version,
            presentation_version,
            digest,
        })
    }

    /// Recompute the recorded profile. A differing digest yields `false`.
    ///
    /// # Errors
    /// Unsupported versions or a refused recomputation produce no verdict.
    pub fn verify(
        &self,
        dataset: &RdfDataset,
        control: &mut CanonicalizationControl<'_>,
    ) -> Result<bool, AttestationError> {
        if self.algorithm.versions() != (self.algorithm_version, self.presentation_version) {
            return Err(AttestationError::Version {
                algorithm: self.algorithm.name(),
                version: self.algorithm_version,
                presentation: self.presentation_version,
            });
        }
        Ok(Self::issue(dataset, self.algorithm, control)?.digest == self.digest)
    }
}

fn frozen<E>(cause: super::ViewCanonError<std::convert::Infallible, E>) -> CanonError {
    match cause {
        super::ViewCanonError::Refused(error) => error,
        super::ViewCanonError::NotReady { error, .. } => match error {},
    }
}

/// Canonical N-Quads under the W3C RDFC-1.0 Recommendation. Every IRI is
/// ordinary data, including the private namespace of the RDF 1.2 overlay.
///
/// # Errors
/// Returns the exact domain or canonicalization refusal. An empty named
/// graph has no N-Quads representation and cannot be silently omitted.
pub fn canonical_rdfc10(
    dataset: &RdfDataset,
    hash: CanonHash,
    control: &mut CanonicalizationControl<'_>,
) -> Result<Canonicalized, AttestationError> {
    strict(dataset, hash, control, CanonOutput::Document, |state| {
        state.run_fallible()
    })
}

fn strict<T>(
    dataset: &RdfDataset,
    hash: CanonHash,
    control: &mut CanonicalizationControl<'_>,
    output: CanonOutput,
    finish: impl FnOnce(CanonState<'_, RdfDataset>) -> Result<T, CanonError>,
) -> Result<T, AttestationError> {
    control.run_in_view(
        dataset,
        SearchRequest::Rdfc10 { hash, output },
        |cause| CanonError::Storage(cause).into(),
        |never| match never {},
        |run| {
            let check = || run.check_stop().map_err(|_| CanonError::Stopped);
            check()?;
            if dataset.reifiers().next().is_some() {
                return Err(Rdfc10Refusal::Reifier.into());
            }
            if dataset.annotations().next().is_some() {
                return Err(Rdfc10Refusal::Annotation.into());
            }
            for graph in dataset.named_graphs() {
                check()?;
                if dataset.named_graph_row_count(graph) == 0 {
                    return Err(Rdfc10Refusal::EmptyGraph.into());
                }
            }
            for q in dataset.quads() {
                check()?;
                for id in [q.s, q.p, q.o].into_iter().chain(q.g) {
                    match dataset.resolve(id) {
                        TermRef::Triple { .. } => return Err(Rdfc10Refusal::TripleTerm.into()),
                        TermRef::Literal {
                            direction: Some(_), ..
                        } => return Err(Rdfc10Refusal::Direction.into()),
                        _ => {}
                    }
                }
            }
            finish(CanonState::new(
                dataset,
                CanonScope::Rdf11,
                CanonPresentation::FlatAssertion,
                hash,
                run,
            ))
            .map_err(AttestationError::Canon)
        },
    )
}
