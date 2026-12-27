// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::num::NonZeroU64;
use std::borrow::Cow;

use purrdf_lex::cbor::{DecodeErrorKind, StructuralError};

use super::statement::{Statement, parse_body};
use crate::v2::fields::Fields;
use crate::v2::signature::SignatureRecord;
use crate::v2::{
    FrameField, Item, LinkState, MalformedReason, PayloadBudget, PayloadCapacity, PayloadState,
    ReadFailure, SegmentCheckError, SignatureInputs, SignatureStatus, WireError,
};

pub(super) type Digest = [u8; 32];
pub(in crate::v2) const MAX_AUTHORITY_FRAME: usize = 8192;

/// One exact native frame range, with the P1 opener and predecessor for its location.
#[derive(Clone, Copy, Debug)]
pub struct AuthorityFrame<'a> {
    /// Original bytes of the single frame, including its P6 signature.
    pub bytes: &'a [u8],
    /// Registry version from the actual opener.
    pub registry: NonZeroU64,
    /// Identifier of the header or resync opener of this segment.
    pub opener: Digest,
    /// Effective identifier immediately preceding this ordinary frame.
    pub predecessor: Digest,
}

/// An authority record could not justify accepting an assertion.
#[derive(Debug)]
#[non_exhaustive]
pub enum AuthorityRejection {
    /// The encoded frame exceeded the protocol ceiling.
    FrameSize(usize),
    /// The decoded native role-tagged manifest exceeded the format ceiling.
    ManifestSize(usize),
    /// The input could not be framed.
    Framing(StructuralError),
    /// A deterministic wire field is malformed.
    Wire(WireError),
    /// The range is not exactly a plain registry 3 native snapshot frame.
    Envelope,
    /// The recorded frame identity did not verify at this predecessor.
    Link,
    /// The P1 payload length or digest failed verification.
    Payload,
    /// The payload does not carry this revision of an authority record.
    RoleOrRevision,
    /// The key identifier in the statement and the signature record differ.
    IssuerMismatch,
    /// P6 did not verify the signature.
    Signature(SignatureStatus),
    /// P6 verified the signature, but the caller does not trust this held key.
    UntrustedKey(Digest),
    /// The signed record has a different purpose.
    Purpose,
    /// The signed binding differs from the selected publication.
    Binding,
    /// The signer lacks the required role and scope.
    Grant,
}

/// A trusted P6 signature over a native authority frame. Role grants are checked separately.
#[derive(Debug)]
pub struct AuthorityProof<'a> {
    pub(super) signer: Digest,
    pub(super) statement: Statement<'a>,
}

impl AuthorityProof<'_> {
    /// The P6 key identifier that signed this record.
    #[must_use]
    pub const fn signer(&self) -> &Digest {
        &self.signer
    }
}

impl<'a> AuthorityFrame<'a> {
    /// Verify the P1 range and its directly attached P6 signature.
    ///
    /// A successful proof establishes the signed payload and issuer. A caller can
    /// inspect an ordinary rejection separately from an operational failure.
    ///
    /// # Errors
    /// The outer result preserves resource and signature backend failures.
    /// The inner result identifies invalid, unavailable or untrusted evidence.
    pub fn verify(
        self,
        keys: &SignatureInputs<'_>,
    ) -> Result<Result<AuthorityProof<'a>, AuthorityRejection>, ReadFailure> {
        self.verify_for(keys, None, None)
    }

    pub(super) fn verify_for(
        self,
        keys: &SignatureInputs<'_>,
        audience: Option<&Digest>,
        credit: Option<&mut crate::v2::read::Credit<'_>>,
    ) -> Result<Result<AuthorityProof<'a>, AuthorityRejection>, ReadFailure> {
        if self.bytes.len() > MAX_AUTHORITY_FRAME {
            return Ok(Err(AuthorityRejection::FrameSize(self.bytes.len())));
        }
        let frame = match Item::first(self.bytes).and_then(|item| match item {
            Some(item) if item.bytes().len() == self.bytes.len() => item.frame(),
            _ => Ok(None),
        }) {
            Ok(Some(frame)) => frame,
            Ok(None) => return Ok(Err(AuthorityRejection::Envelope)),
            Err(cause) if cause.kind() == DecodeErrorKind::TooLong => {
                return Err(ReadFailure::Framing(cause));
            }
            Err(cause) => return Ok(Err(AuthorityRejection::Framing(cause))),
        };
        if self.registry != super::transport::REGISTRY
            || frame.field(FrameField::FrameType) != [19]
            || frame.field(FrameField::Critical) != [0xf4]
            || frame.field(FrameField::Transparent) != [0xf4]
            || frame.field(FrameField::Content) != [0x80]
            || frame.field(FrameField::Storage) != [0x81, 1]
        {
            return Ok(Err(AuthorityRejection::Envelope));
        }
        let cap = MAX_AUTHORITY_FRAME as u64;
        let mut budget = PayloadBudget::new(PayloadCapacity {
            stored_bytes_per_frame: cap,
            decoded_bytes_per_frame: cap,
            decoded_bytes_per_read: cap,
        });
        let checked = frame
            .check(&self.predecessor, None, self.registry, &mut budget)
            .map_err(|cause| ReadFailure::Segment(SegmentCheckError::Payload(cause)))?;
        if let Some(cause) = checked.malformed {
            return Ok(Err(AuthorityRejection::Wire(cause)));
        }
        let (LinkState::Linked, Some(id)) = (checked.link.state, checked.link.effective_identifier)
        else {
            return Ok(Err(AuthorityRejection::Link));
        };
        let PayloadState::Verified(Cow::Borrowed(payload)) = checked.payload.state else {
            return Ok(Err(AuthorityRejection::Payload));
        };
        let mut signatures = frame.read_field(FrameField::Signatures);
        let signature = signatures
            .record(1)
            .and_then(|()| SignatureRecord::read(&mut signatures, self.registry));
        let signature = match signature {
            Ok(record) => record,
            Err(cause) => return Ok(Err(AuthorityRejection::Wire(cause))),
        };
        let mut fields = Fields::new(payload);
        let proof = match fields
            .record(2)
            .and_then(|()| fields.fixed_uint(3, MalformedReason::UnregisteredValue))
            .map_err(AuthorityRejection::Wire)
            .and_then(|()| parse_body(fields.remaining(), audience))
        {
            Ok((signer, statement)) if signer == *signature.key_id => {
                AuthorityProof { signer, statement }
            }
            Ok(_) => return Ok(Err(AuthorityRejection::IssuerMismatch)),
            Err(cause) => return Ok(Err(cause)),
        };
        if let Some(credit) = credit.as_deref() {
            credit
                .observe(crate::v2::StageTag::SignatureVerification)
                .map_err(ReadFailure::Stopped)?;
        }
        let status = keys.verify(&signature, &self.opener, &id, 0, credit)?;
        Ok(if status != SignatureStatus::Valid {
            Err(AuthorityRejection::Signature(status))
        } else if keys.trusted_keys().binary_search(signature.key_id).is_err() {
            Err(AuthorityRejection::UntrustedKey(*signature.key_id))
        } else {
            Ok(proof)
        })
    }
}

impl thin_rust_error::StructuredError for AuthorityRejection {
    thin_rust_error::error_visit! {
        FrameSize(size) => "authority-frame-size" { "bytes" => ByteCount(*size as u128) },
        ManifestSize(size) => "authority-manifest-size" { "bytes" => ByteCount(*size as u128) },
        Framing(cause) => "authority-framing" { "cause" => Cause(cause) },
        Wire(cause) => "authority-wire" { "cause" => Cause(cause) },
        Envelope => "authority-envelope" {},
        Link => "authority-link" {},
        Payload => "authority-payload" {},
        RoleOrRevision => "authority-role-or-revision" {},
        IssuerMismatch => "authority-issuer-mismatch" {},
        Signature(status) => "authority-signature" { "status" => Record(status) },
        UntrustedKey(id) => "authority-untrusted-key" { "key" => Bytes(id) },
        Purpose => "authority-purpose" {},
        Binding => "authority-binding" {},
        Grant => "authority-grant" {},
    }
}

thin_rust_error::variant_from!(AuthorityRejection { Wire(WireError) });
