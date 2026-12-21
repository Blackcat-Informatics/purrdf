// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! A P10 publication binds the exact graph state and a P1 payload
//! digest. Its audience grant is an independent host input.

use super::{Digest, Error, Meter, Required, Resource, Status, ValueName};
use crate::v2::{
    Referent, ResolvedReferent,
    references::StateResolution,
    snapshot::{AcceptedSnapshot, SnapshotSelection},
};

/// Required graph binding for a frozen manifest.
#[derive(Clone, Copy)]
pub enum Graph<'a> {
    /// The graph referent alone makes no projection claim.
    State(Digest),
    /// Public native projection with separately admitted QS-6 evidence.
    Projection {
        /// Exact selection from the publication's catalog.
        selection: &'a SnapshotSelection,
        /// Independently admitted P10 derivation and family scope.
        accepted: &'a AcceptedSnapshot<'a>,
        /// Audience approved for the selected publication.
        audience: Digest,
    },
}
purrdf_hash::debug_non_exhaustive!(['a] Graph<'a> {});

impl Status {
    pub(super) fn combine(self, other: Self) -> Self {
        let rank = |s| match s {
            Self::Invalid => 0,
            Self::Opaque => 1,
            Self::Unavailable => 2,
            Self::Incomplete => 3,
            Self::Unsupported => 4,
            Self::Untrusted | Self::Absent => 5,
            Self::Verified => 6,
        };
        if rank(self) <= rank(other) {
            self
        } else {
            other
        }
    }
}

impl Graph<'_> {
    pub(super) const fn pins(self) -> (Digest, Option<Digest>) {
        match self {
            Self::State(id) => (id, None),
            Self::Projection { accepted, .. } => (
                accepted.selection().state,
                Some(accepted.selection().manifest),
            ),
        }
    }

    pub(super) fn check(
        self,
        required: &Required<'_>,
        image: ValueName,
        manifest: usize,
        missing_binding: &mut bool,
        meter: &mut Meter,
    ) -> Result<Status, Error> {
        let Required {
            graph,
            bytes,
            check,
            ..
        } = required;
        let (id, _) = self.pins();
        meter.debit(Resource::References, 1)?;
        match graph.state_resolution(&id) {
            StateResolution::Missing => return Ok(Status::Incomplete),
            StateResolution::Unavailable => return Ok(Status::Unavailable),
            StateResolution::Named(state) if state.location.end > manifest => {
                return Ok(Status::Invalid);
            }
            StateResolution::Named(state) => meter.replay(state)?,
        }
        let budget = super::super::meter::Verification::new(meter);
        let state = graph.replay_state(&id, &check.keys.metered(&budget));
        budget.finish()?;
        let Some(state) = state? else {
            return Ok(Status::Incomplete);
        };
        let Self::Projection {
            selection,
            accepted,
            audience,
        } = self
        else {
            return Ok(Status::Verified);
        };
        let binding = selection.binding();
        let claim = accepted.selection();
        if binding.state != id
            || binding.variant != claim.scope.projection
            || binding.manifest.digest != claim.manifest
            || selection.layout_revision() != claim.scope.layout_revision
            || selection.dataset() != claim.dataset
            || selection.counts()[1] != claim.quad_count
            || check
                .requested
                .use_for
                .is_none_or(|(_, requested)| audience != requested)
        {
            return Ok(Status::Invalid);
        }
        let refs = &state.references;
        meter.debit(Resource::Work, refs.bindings.len() as u64)?;
        if refs.visible.hides_blob(&image.digest) {
            *missing_binding = true;
            return Ok(Status::Opaque);
        }
        let mut visible = false;
        let mut hidden = false;
        for (i, binding) in refs.bindings.iter().enumerate() {
            if binding.referent == Referent::Blob(image.digest) {
                if refs.visible.hides_binding(i) {
                    hidden = true;
                } else {
                    visible = true;
                }
            }
        }
        if !visible
            || !matches!(
                refs.referents.get(&Referent::Blob(image.digest)),
                Some(ResolvedReferent::Blob(found)) if *found == image
            )
        {
            *missing_binding = true;
            return Ok(if hidden {
                Status::Opaque
            } else {
                Status::Incomplete
            });
        }
        meter.debit(Resource::Work, graph.snapshot_publications.len() as u64)?;
        if !graph.snapshot_publications.iter().any(|(end, catalog)| {
            *end == selection.extent() && catalog.publication() == selection.publication()
        }) {
            return Ok(Status::Incomplete);
        }
        let location = binding.manifest;
        let offset = usize::try_from(location.start).map_err(|_| Error::Overflow)?;
        let length = usize::try_from(location.encoded).map_err(|_| Error::Overflow)?;
        meter.debit(Resource::Work, location.encoded)?;
        if bytes.get(offset..).and_then(|t| t.get(..length)) != Some(selection.manifest().encoded())
        {
            return Ok(Status::Invalid);
        }
        Ok(Status::Verified)
    }
}
