// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use super::ProjectionVariant;
use super::authority::{AuthorityFrame, AuthorityProof, AuthorityRejection, Digest};
use super::statement::Statement;
use crate::v2::fields::Fields;
use crate::v2::payload::payload_digest;
use crate::v2::{MalformedReason, ReadFailure, SignatureInputs, WireError};

/// Complete public scope for a revision-one grant under the P3 projection law.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DerivationScope<'a> {
    /// Opaque history identity established by the caller.
    pub history: Digest,
    /// Selected projection variant.
    pub projection: ProjectionVariant,
    /// Native manifest construction revision.
    pub layout_revision: u64,
    /// Complete, sorted native family codes including the dictionary and inventory.
    pub families: &'a [u8],
}

/// Authorization for a specific P6 issuer to certify an exact scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DerivationGrant<'a> {
    /// Caller-trusted P6 key identifier.
    pub signer: Digest,
    /// Facts this key may certify.
    pub scope: DerivationScope<'a>,
}

/// Expected publication binding, supplied independently of the authority frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SelectedSnapshot<'a> {
    /// History, projection and complete scope.
    pub scope: DerivationScope<'a>,
    /// Effective identifier of the selected P3 state.
    pub state: Digest,
    /// Number of distinct projected quads.
    pub quad_count: u64,
    /// Digest of the P3 import of quads and explicit empty graphs.
    pub dataset: Digest,
    /// P1 payload digest of the role-tagged native manifest.
    pub manifest: Digest,
}

/// Result of checking the manifest block against its selected pin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ManifestIntegrity {
    /// The manifest payload matches its selected P1 identity.
    Verified,
    /// The supplied payload hashes to another identity.
    Mismatch,
    /// No manifest was supplied.
    Missing,
    /// Manifest bytes exceeded the caller's limit.
    Capacity,
    /// The format ceiling prevented hashing a malformed manifest.
    InvalidSize,
}

/// Evidence that the signed representation derives from the named source state.
#[derive(Debug)]
#[non_exhaustive]
pub enum Derivation<'a> {
    /// A local QS-6 check verified the offered layout against the named source.
    Rebuilt(CertifiedDerivation<'a>),
    /// A local QS-6 check proved a discrepancy in the offered layout.
    Contradicted,
    /// A trusted issuer with a matching grant signed these exact facts.
    Attested(AcceptedSnapshot<'a>),
    /// The manifest, signature, or an accepted local reconstruction was unavailable.
    Unestablished,
    /// The supplied publication or proof could not establish the requested binding.
    Rejected(AuthorityRejection),
}

/// Independent outcomes for physical manifest integrity and source derivation.
#[derive(Debug)]
pub struct DerivationEvidence<'a> {
    /// Integrity is limited to the supplied manifest block.
    pub integrity: ManifestIntegrity,
    /// How the selected representation was established.
    pub derivation: Derivation<'a>,
}

/// Outcome of checking every advertised family against the named native projection.
/// Only the native QS-6 certifier can construct this record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NativeReconstruction<'a> {
    pub(super) selection: SelectedSnapshot<'a>,
    pub(super) agrees: bool,
}

/// An exact publication binding with local or delegated derivation evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AcceptedSnapshot<'a> {
    selection: SelectedSnapshot<'a>,
    signer: Option<Digest>,
}

impl<'a> AcceptedSnapshot<'a> {
    /// State, projection, representation and capabilities covered by the evidence.
    #[must_use]
    pub const fn selection(&self) -> &SelectedSnapshot<'a> {
        &self.selection
    }

    /// P6 issuer for delegated certification. Local reconstruction needs no signer.
    #[must_use]
    pub const fn signer(&self) -> Option<&Digest> {
        self.signer.as_ref()
    }
}

impl<'a> DerivationEvidence<'a> {
    /// Return the selection against which a query can verify its deciding blocks.
    #[must_use]
    pub const fn accepted(&self) -> Option<AcceptedSnapshot<'a>> {
        match &self.derivation {
            Derivation::Rebuilt(certified) => Some(AcceptedSnapshot {
                selection: certified.0,
                signer: None,
            }),
            Derivation::Attested(accepted) => Some(*accepted),
            _ => None,
        }
    }
}

fn code(fields: &mut Fields<'_>, expected: u64) -> Result<(), WireError> {
    fields.fixed_uint(expected, MalformedReason::ForbiddenCombination)
}

/// A public representation whose checked layout matches the named projection.
/// Its statement can be issued on a directly signed native authority frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CertifiedDerivation<'a>(pub(super) SelectedSnapshot<'a>);

pub(super) const LAST_FAMILY: u8 = 10;

pub(super) fn supported_families(ids: &[u8]) -> bool {
    ids.starts_with(&[0, 1, 2, 3, 4, 5])
        && ids.windows(2).all(|v| v[0] < v[1])
        && ids.last().is_some_and(|&v| v <= LAST_FAMILY)
}

impl<'a> SelectedSnapshot<'a> {
    fn manifest_matches(self, payload: &[u8]) -> Result<bool, WireError> {
        let mut r = Fields::new(payload);
        r.record(2)?;
        code(&mut r, 2)?; // Native block role.
        let offset = r.offset();
        let width = r.array()?;
        if !matches!(width, 7 | 8) {
            return Err(WireError::new(MalformedReason::WrongLength, offset));
        }
        code(&mut r, 0)?; // Manifest block.
        if r.uint()? != self.scope.layout_revision || r.fixed_bytes::<32>()? != &self.dataset {
            return Ok(false);
        }
        r.uint()?; // Terms.
        if r.uint()? != self.quad_count {
            return Ok(false);
        }
        r.uint()?; // Named graphs.
        if r.array()? != self.scope.families.len() as u64 {
            return Ok(false);
        }
        for &family in self.scope.families {
            r.record(2)?;
            if r.uint()? != u64::from(family) {
                return Ok(false);
            }
            match r.array()? {
                4 => {
                    r.fixed_bytes::<32>()?;
                    let distance = r.uint()?;
                    let encoded = r.uint()?;
                    let decoded = r.uint()?;
                    if encoded == 0 || decoded == 0 || distance < encoded {
                        return Ok(false);
                    }
                }
                2 => {
                    code(&mut r, 3)?;
                    for _ in 0..r.array()? {
                        r.closed_value()?;
                    }
                }
                _ => return Ok(false),
            }
        }
        if width == 8 {
            r.record(2)?;
            r.uint()?; // The mask is certified separately from these families.
            r.record(4)?;
            r.fixed_bytes::<32>()?;
            let distance = r.uint()?;
            let encoded = r.uint()?;
            let decoded = r.uint()?;
            // This detached payload has no absolute offset. Selection checks
            // that the entire referenced page lies in the representation.
            if encoded == 0 || encoded > distance || encoded.max(decoded) > super::catalog::PAGE {
                return Ok(false);
            }
        }
        r.finish()?;
        Ok(true)
    }

    fn supports(self) -> bool {
        self.scope.layout_revision == 1 && supported_families(self.scope.families)
    }

    fn delegation(
        self,
        proof: &AuthorityProof<'_>,
        grants: &[DerivationGrant<'_>],
    ) -> Derivation<'a> {
        match &proof.statement {
            Statement::Checkpoint(_) => Derivation::Rejected(AuthorityRejection::Purpose),
            Statement::Derivation(signed) if *signed != self => {
                Derivation::Rejected(AuthorityRejection::Binding)
            }
            Statement::Derivation(_)
                if grants.contains(&DerivationGrant {
                    signer: proof.signer,
                    scope: self.scope,
                }) =>
            {
                Derivation::Attested(AcceptedSnapshot {
                    selection: self,
                    signer: Some(proof.signer),
                })
            }
            Statement::Derivation(_) => Derivation::Rejected(AuthorityRejection::Grant),
        }
    }
}

/// Check the selected public manifest before accepting local or delegated evidence.
/// A completed native QS-6 reconstruction takes precedence over delegation.
///
/// # Errors
/// Returns operational failures from P1 decoding or P6 verification.
pub fn check_derivation<'a>(
    selected: SelectedSnapshot<'a>,
    manifest: Option<&[u8]>,
    max_manifest_bytes: usize,
    proof: Option<AuthorityFrame<'_>>,
    keys: &SignatureInputs<'_>,
    grants: &[DerivationGrant<'_>],
    local: Option<&NativeReconstruction<'_>>,
) -> Result<DerivationEvidence<'a>, ReadFailure> {
    let unavailable = |integrity| DerivationEvidence {
        integrity,
        derivation: Derivation::Unestablished,
    };
    let Some(manifest) = manifest else {
        return Ok(unavailable(ManifestIntegrity::Missing));
    };
    if manifest.len() > 4096 {
        return Ok(DerivationEvidence {
            integrity: ManifestIntegrity::InvalidSize,
            derivation: Derivation::Rejected(AuthorityRejection::ManifestSize(manifest.len())),
        });
    }
    if manifest.len() > max_manifest_bytes {
        return Ok(unavailable(ManifestIntegrity::Capacity));
    }
    if payload_digest(manifest) != selected.manifest {
        return Ok(unavailable(ManifestIntegrity::Mismatch));
    }
    let derivation = match selected.manifest_matches(manifest) {
        Err(error) => Derivation::Rejected(AuthorityRejection::Wire(error)),
        Ok(false) => Derivation::Rejected(AuthorityRejection::Binding),
        Ok(true) if !selected.supports() => Derivation::Rejected(AuthorityRejection::Binding),
        Ok(true) => {
            if let Some(rebuilt) = local {
                if rebuilt.selection != selected {
                    Derivation::Rejected(AuthorityRejection::Binding)
                } else if rebuilt.agrees {
                    Derivation::Rebuilt(CertifiedDerivation(selected))
                } else {
                    Derivation::Contradicted
                }
            } else if let Some(frame) = proof {
                match frame.verify(keys)? {
                    Ok(proof) => selected.delegation(&proof, grants),
                    Err(cause) => Derivation::Rejected(cause),
                }
            } else {
                Derivation::Unestablished
            }
        }
    };
    Ok(DerivationEvidence {
        integrity: ManifestIntegrity::Verified,
        derivation,
    })
}
