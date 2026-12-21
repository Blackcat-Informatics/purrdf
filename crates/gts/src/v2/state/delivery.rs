// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! One layer of P8 transport for an intact signed release.

use super::{Admission, Digest, Error, Meter, Release, Resource, ValueName};
use crate::v2::{
    ReadGraph, ReadLimits, SignatureInputs, sealing::SealingInputs, secure::Acceptance,
};

/// Independent authorization for an exact signed prefix. Supply the
/// required publisher set, its trusted checkpoint and any opening keys.
#[derive(Clone, Copy)]
pub struct Grant<'a> {
    /// Every trusted publisher must authenticate the prefix.
    pub publishers: &'a SignatureInputs<'a>,
    /// Independently issued P7 checkpoint under that publisher policy.
    pub checkpoint: Digest,
    /// Keys for this view only.
    pub opening: Option<&'a SealingInputs>,
}
purrdf_hash::debug_non_exhaustive!(Grant<'_> {});

/// Authority to extract a complete private blob. The outer checkpoint
/// must bind the independently approved audience, including recipients,
/// key context and the absence of public metadata about the release.
pub struct Delivery<'a> {
    /// Strict grant for the entire outer file.
    pub outer: Grant<'a>,
    /// Expected P8 segment key identifier for the sealed member.
    pub audience: Digest,
    /// Independently expected P4 pin of the original signed release.
    pub member: ValueName,
}
purrdf_hash::debug_non_exhaustive!(Delivery<'_> {});

impl Delivery<'_> {
    /// Open exactly one layer and lend the independently admitted release
    /// and outer evidence to the authorized host. Share the P12 meter and
    /// the remaining P7 read capacities across both reads. The inner release
    /// retains its original bytes, release identity and signer grants.
    /// Protect any output retained by the host.
    ///
    /// # Errors
    /// Reject unavailable keys, missing or conflicting member evidence,
    /// exhausted limits or failed authentication before calling the host.
    /// Return the host's own refusal if it declines the admitted release.
    pub fn open<T>(
        &self,
        carrier: &[u8],
        admission: Admission,
        inner: Grant<'_>,
        limits: ReadLimits,
        meter: &mut Meter,
        consume: impl FnOnce(&Release<'_>, &Acceptance, &mut Meter) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let keys = self.outer.opening.ok_or(Error::Opaque)?;
        let (graph, evidence) = Release::authenticate(
            carrier,
            limits,
            self.outer.publishers,
            &self.outer.checkpoint,
            Some(keys),
            meter,
            crate::v2::secure::Traversal::DeferBundle,
        )?;
        let ReadGraph::Second(graph) = graph else {
            return Err(Error::Invalid);
        };
        let mut graph = graph.require_complete_content()?;
        if !graph.sealed_member_findings.is_empty()
            || !graph.seal_scope_violations.is_empty()
            || !graph.blob_length_conflicts.is_empty()
            || !graph.key_findings.is_empty()
        {
            return Err(Error::Invalid);
        }
        let mut members = graph.private_members.0.iter().copied().peekable();
        let mut selected = None;
        for (index, blob) in graph.blobs.iter().enumerate() {
            let key = members.next_if(|&(i, _)| i == index).map(|(_, key)| key);
            meter.debit(Resource::References, 1)?;
            if blob.name != self.member {
                continue;
            }
            if key != Some(self.audience) {
                return Err(Error::Denied);
            }
            meter.debit(Resource::Decoded, blob.bytes.len() as u64)?;
            if meter.unit(&blob.bytes)? != self.member.digest {
                return Err(Error::Mismatch);
            }
            selected = Some(index);
        }
        let index = selected.ok_or(Error::Incomplete)?;
        let budget = super::meter::Verification::new(meter);
        let remaining = graph.finish_carrier(limits, &self.outer.publishers.metered(&budget), keys);
        budget.finish()?;
        let release = Release::admit_signed(
            &graph.blobs[index].bytes,
            admission,
            remaining?,
            inner.publishers,
            &inner.checkpoint,
            inner.opening,
            meter,
        )?;
        consume(&release, &evidence, meter)
    }
}
