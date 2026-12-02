// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Queryable snapshot bindings and evidence over a selected GTS state.

mod authority;
mod freshness;
mod statement;
mod trust;

pub use authority::{AuthorityFrame, AuthorityProof, AuthorityRejection};
pub use freshness::{CheckpointGrant, Freshness, check_freshness};
pub use statement::{PublicCheckpoint, authority_statement_issuer};
pub use trust::{
    AcceptedSnapshot, CertifiedDerivation, Derivation, DerivationEvidence, DerivationGrant,
    DerivationScope, ManifestIntegrity, NativeReconstruction, PublicProjection, SelectedSnapshot,
    check_derivation,
};

#[cfg(test)]
mod authority_tests;
