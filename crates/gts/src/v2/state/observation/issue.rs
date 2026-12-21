// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Freeze a manifest and issue zero or more individual signed judgments.
//! The validated condition and outcome come from the authorized caller.

use super::{
    Error, Frozen, Meter, Plain, Release, Resource, Statement, Subject, ValidatorGrant, evidence,
};
use crate::{
    cose::composite::SigningKey,
    v2::{
        CompositeSigning, SegmentWriter,
        signature::{COMPOSITE, key_identifier},
    },
};

/// Independent authorization and key custody for one scoped assertion.
/// Only the holder evaluates the policy. Signing neither dispatches a
/// program nor validates its output.
pub struct Attestation<'a> {
    /// Exact claim to sign. Use a separate claim for each validator.
    pub statement: &'a Statement<'a>,
    /// Authorization for this time, subject, role and complete scope.
    pub grant: ValidatorGrant<'a>,
    /// Independently admitted audience when signing evidence of execution.
    pub invocation_audience: Option<super::Digest>,
    /// Current trusted Unix second, independent of the claimed instant.
    pub at: i64,
    /// Signing key held by the authorized caller.
    pub key: &'a SigningKey,
    /// Host randomness policy for this individual signature.
    pub mode: CompositeSigning<'a>,
}
purrdf_hash::debug_non_exhaustive!(['a] Attestation<'a> {});

/// Complete original carrier for independent verification. Protect its
/// contents under the full-image export grant, including during transfer.
pub struct Archive(Plain);
purrdf_hash::debug_non_exhaustive!(Archive {});

impl Archive {
    /// Original release, image, manifest, signed frames and covering commit.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.0.0
    }
}

impl Release<'_> {
    /// Publish an admitted export with zero or more independent observations.
    /// Pass the complete set of later evidence objects in publication order.
    /// Supply release assets through their original bindings. The export
    /// grant must permit disclosure of every object to the intended audience.
    /// Keep this complete byte sequence when sealing or archiving the result.
    ///
    /// # Errors
    /// Refuse foreign subjects, ungranted signing, malformed fields, expired
    /// roles, inaccessible dependencies, failed signatures and exhausted limits.
    pub fn archive(
        &self,
        frozen: &Frozen,
        evidence_objects: &[&[u8]],
        attestations: Vec<Attestation<'_>>,
        meter: &mut Meter,
    ) -> Result<Archive, Error> {
        let subject = Subject::frozen(frozen);
        if !subject.admitted(self) {
            return Err(Error::Mismatch);
        }
        for n in [evidence_objects.len(), attestations.len()] {
            if n > 1024 {
                return Err(Error::Capacity {
                    resource: Resource::References,
                    requested: n as u64,
                });
            }
            meter.debit(Resource::References, n as u64)?;
        }
        let [(image, pixels), (manifest, record)] = frozen.objects();
        let mut sizes = Vec::new();
        sizes.try_reserve_exact(2 + evidence_objects.len() + attestations.len())?;
        let mut objects = super::Objects::default();
        objects.try_reserve(2 + evidence_objects.len())?;
        objects.insert(image.digest, pixels);
        objects.insert(manifest.digest, record);
        for &asset in evidence_objects {
            let length = asset.len() as u64;
            meter.debit(Resource::Input, length)?;
            let digest = meter.unit(asset)?;
            objects.insert(digest, asset);
            sizes.push((length, false));
        }
        sizes.push((image.length, false));
        sizes.push((manifest.length, false));
        let mut signatures = Vec::new();
        signatures.try_reserve_exact(attestations.len())?;
        for issuer in attestations {
            let statement = issuer.statement;
            let body = statement.encode(self, meter)?;
            meter.hash(evidence::KEY_MESSAGE)?;
            let signer = key_identifier(COMPOSITE, &issuer.key.verifying_key().to_bytes());
            if !statement
                .scope
                .admits_invocation(issuer.invocation_audience)
                || signer != statement.signer
                || !issuer.grant.permits(&subject, statement, issuer.at)
            {
                return Err(Error::Denied);
            }
            self.check_dependencies(&objects, &subject, &statement.scope, meter)?;
            sizes.push((body.0.len() as u64, true));
            signatures.push((body, issuer.key, issuer.mode));
        }

        let prefix = self.prefix.len() as u64;
        meter.debit(Resource::Work, prefix)?;
        meter.debit(Resource::Written, prefix)?;
        let length = evidence::price_segment(&sizes, meter)?
            .checked_add(prefix)
            .ok_or(Error::Overflow)?;
        let mut data = Plain(Vec::new());
        data.0
            .try_reserve_exact(usize::try_from(length).map_err(|_| Error::Overflow)?)?;
        data.0.extend_from_slice(self.prefix);
        let mut writer = SegmentWriter::new(&mut data.0).map_err(Error::Storage)?;
        for &bytes in evidence_objects {
            writer.add_blob(bytes, None)?;
        }
        writer.add_blob(pixels, None)?;
        writer.add_blob(record, None)?;
        for (body, key, mode) in signatures {
            writer.attest_blob(&body.0, key, mode)?;
        }
        writer.add_commit()?;
        drop(writer);
        if data.0.len() as u64 != length {
            return Err(Error::Invalid);
        }
        Ok(Archive(data))
    }
}
