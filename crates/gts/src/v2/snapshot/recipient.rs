// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Recipient source visibility and disclosure under P8 sections 6.10 and 10.

use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};

use super::{ProjectionError, ProjectionVariant, RdfGraph, SnapshotProjection};

/// A private selection under the P3 bytewise projection law.
///
/// Supply the authenticated principal, history, audience and current generations
/// independently of the source and publication. Use distinct generations whenever
/// the policy or effective source access changes, including a revocation.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct RecipientScope<'a> {
    /// Opaque identity of the principal or authorization equivalence class.
    pub principal: &'a [u8],
    /// History selected by the application.
    pub history: [u8; 32],
    /// Effective identifier of the source commit.
    pub state: [u8; 32],
    /// Suppression rule for this selection.
    pub variant: ProjectionVariant,
    /// Private audience granted access to the complete projection.
    pub audience: [u8; 32],
    /// Current disclosure policy generation.
    pub policy_generation: u64,
    /// Current source key access generation.
    pub source_key_generation: u64,
}
purrdf_hash::debug_non_exhaustive!(RecipientScope<'_> {});

/// One complete private source projection. Keep it inside the authorized context.
///
/// This establishes visibility only. Check the publication, its derivation and
/// the authority to disclose it independently.
pub struct RecipientVisibility<'a> {
    scope: RecipientScope<'a>,
    projection: SnapshotProjection,
}
purrdf_hash::debug_non_exhaustive!(RecipientVisibility<'_> {});

impl<'a> RecipientVisibility<'a> {
    /// Admit the selected run under the principal's own source keys.
    ///
    /// Supply a graph read under the access identified by `scope`. Establish
    /// current authorization independently. A missing seal through the named
    /// commit makes the selected run unavailable. Later seals cannot change it.
    ///
    /// # Errors
    /// Returns a registry, state replay, projection or labelling failure.
    #[expect(
        clippy::result_large_err,
        reason = "retain the original read refusal without a second allocation"
    )]
    pub fn admit(
        graph: &RdfGraph<'_>,
        scope: RecipientScope<'a>,
        limit: Limit,
        capacity: &mut LabellingCapacity<'_>,
    ) -> Result<Self, ProjectionError> {
        let projection = graph.snapshot_projection(scope.state, scope.variant, limit, capacity)?;
        Ok(Self { scope, projection })
    }

    /// Return the projection only under a fresh authorization for the same selection.
    ///
    /// Pass the independently authorized scope on every use, or `None` if
    /// authorization is absent or revoked. Never derive this grant from a key.
    #[must_use]
    pub fn projection(
        &self,
        authorized: Option<RecipientScope<'_>>,
    ) -> Option<&SnapshotProjection> {
        (authorized == Some(self.scope)).then_some(&self.projection)
    }
}

/// Check that every holder of an output key can receive every contributing source.
///
/// Supply the full holder list, including directly provisioned keys, and one
/// independently established grant list per source. Include sources of hidden
/// suppressions. An absent holder list or grant inventory cannot justify release.
#[must_use]
pub fn may_disclose_to<P: Eq>(holders: &[P], grants: &[&[P]]) -> bool {
    !holders.is_empty()
        && !grants.is_empty()
        && grants
            .iter()
            .all(|grant| holders.iter().all(|holder| grant.contains(holder)))
}
