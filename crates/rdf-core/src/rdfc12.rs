// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The extended PurRDF canonicalization profile.
//!
//! Recompute a recorded digest with its original [`CANON_PROFILE_ID`],
//! [`CANON_PROFILE_VERSION`], presentation and blank-node hash. Both the
//! overlay and flat forms use `c14nN` labels, select SHA-256 or SHA-384
//! and enforce the profile's reserved vocabulary rules. Neither text
//! presentation records empty named graph declarations.
//!
//! Use [`crate::canonical_rdfc10`] for standard canonical N-Quads and
//! [`crate::datasets_isomorphic`] for complete dataset comparison.

pub use crate::ir::canon::{
    CANON_CORPUS_DIGEST, CANON_PRESENTATION_FLAT_ASSERTION_ID,
    CANON_PRESENTATION_FLAT_ASSERTION_VERSION, CANON_PRESENTATION_OVERLAY_ID,
    CANON_PRESENTATION_OVERLAY_VERSION, CANON_PROFILE_ID, CANON_PROFILE_VERSION, CanonHash,
    CanonPresentation, FlatBlake3Measured, RDFC_V2_CORPUS_POLICY, RESERVED_NAMESPACE,
    RdfcActiveGroup, RdfcActivePath, RdfcCandidateProgress, RdfcGroupLabels, RdfcGroupObservation,
    RdfcGroupObservations, RdfcGroupStats, RdfcRefusalObservation, RdfcRootProgress,
    RdfcSearchContext, ReservedVocabulary, canonical_relabel, canonical_relabel_with_mapping,
    check_admissible, check_admissible_flat_view, check_admissible_view, try_canonical_blake3_view,
    try_canonical_sha256_view, try_canonicalize, try_canonicalize_flat_graph_view,
    try_canonicalize_flat_view, try_canonicalize_graph_view, try_canonicalize_sha256_view,
    try_canonicalize_view, try_canonicalize_with, try_flat_blake3_measured_view,
    try_flat_blake3_view, try_flat_digest_view, try_graph_digest_view,
};
pub use crate::ir::canon::{
    CanonFamily, CanonRequest, PreparedCanon, PreparedCanonError, PreparedRefusal,
    prepare_canon_view, try_blake3_prepared_view, try_canonicalize_prepared_view,
    try_digest_prepared_view, try_lines_digest_prepared_view,
};
