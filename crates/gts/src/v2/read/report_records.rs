// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::io::{self, Write};

use purrdf_ed25519::EncodedVerificationError;
use purrdf_lex::cbor::head;

use crate::v2::fields::write_option;
use crate::v2::{
    CanonicalDifferenceReason, CanonicalLabellingCheck, CanonicalLabellingDifference,
    CanonicalLabellingUnchecked, CanonicalStorageCheck, CanonicalStructureCheck,
    CanonicalStructureDifference, RebuildResult, RebuildState, SegmentCanonicalCheck,
    SignatureCheck, SignatureInvalid, SignatureStatus, SignatureUnverified, Visibility,
};

impl SegmentCanonicalCheck {
    /// Write the P7 canonical result, independently of the corresponding finding.
    ///
    /// # Errors
    /// Returns the sink error if the record cannot be written.
    pub fn write_read_result<W: Write + ?Sized>(self, sink: &mut W) -> io::Result<()> {
        sink.write_all(&[0x85, 0xf4 + u8::from(self.claimed)])?;
        sink.write_all(match self.structure {
            CanonicalStructureCheck::Verified => &[0x81, 1],
            CanonicalStructureCheck::NotClaimed => &[0x82, 2, 5],
            CanonicalStructureCheck::ExceedsCapacity => &[0x82, 2, 2],
            CanonicalStructureCheck::ReadFailed => &[0x82, 2, 7],
            CanonicalStructureCheck::Failed { .. } => &[0x81, 3],
        })?;
        sink.write_all(match self.labelling {
            CanonicalLabellingCheck::Verified => &[0x81, 1],
            CanonicalLabellingCheck::Failed { .. } => &[0x81, 3],
            CanonicalLabellingCheck::Unchecked(CanonicalLabellingUnchecked::ExceedsCapacity) => {
                &[0x82, 2, 2]
            }
            CanonicalLabellingCheck::Unchecked(CanonicalLabellingUnchecked::LabellingRefused) => {
                &[0x82, 2, 3]
            }
            CanonicalLabellingCheck::Unchecked(CanonicalLabellingUnchecked::ReadFailed) => {
                &[0x82, 2, 7]
            }
            CanonicalLabellingCheck::Unchecked(CanonicalLabellingUnchecked::NotClaimed) => {
                &[0x82, 2, 5]
            }
        })?;
        sink.write_all(match self.storage {
            CanonicalStorageCheck::Verified => &[0x81, 1],
            CanonicalStorageCheck::Differs => &[0x81, 3],
            CanonicalStorageCheck::NotClaimed => &[0x82, 2, 5],
            CanonicalStorageCheck::ExceedsCapacity => &[0x82, 2, 2],
            CanonicalStorageCheck::EncoderNotHeld => &[0x82, 2, 4],
            CanonicalStorageCheck::ReadFailed => &[0x82, 2, 7],
        })?;
        write_option(sink, self.first_difference, |sink, difference| {
            sink.write_all(&[0x82, canonical_check_code(difference.reason)])?;
            head::write_head(sink, 0, difference.position as u64)
        })
    }
}

pub(super) const fn canonical_check_code(reason: CanonicalDifferenceReason) -> u8 {
    use CanonicalLabellingDifference::{BlankLabels, ContentDigest};
    use CanonicalStructureDifference::{
        Bindings, BlobRegion, Commit, FrameSequence, Header, Index, Rows, Suppression, Terms,
        ValueRegion,
    };
    match reason {
        CanonicalDifferenceReason::Structure(rule) => match rule {
            Header => 1,
            FrameSequence => 2,
            Terms => 3,
            Rows => 4,
            ValueRegion => 5,
            BlobRegion => 6,
            Bindings => 7,
            Suppression => 8,
            Commit => 9,
            Index => 10,
        },
        CanonicalDifferenceReason::Labelling(BlankLabels) => 11,
        CanonicalDifferenceReason::Labelling(ContentDigest) => 12,
    }
}

impl Visibility {
    /// Write the deterministic P7 visibility state.
    ///
    /// # Errors
    /// Returns the sink error if the record cannot be written.
    pub fn write_read_result<W: Write + ?Sized>(self, sink: &mut W) -> io::Result<()> {
        match self {
            Self::Complete {
                unauthenticated_suppress,
            } => {
                sink.write_all(&[0x82, 1])?;
                head::write_head(sink, 0, unauthenticated_suppress)
            }
            Self::Incomplete {
                unfolded_suppress,
                unopened_sealed,
                unauthenticated_suppress,
            } => {
                sink.write_all(&[0x84, 2])?;
                head::write_head(sink, 0, unfolded_suppress)?;
                head::write_head(sink, 0, unopened_sealed)?;
                head::write_head(sink, 0, unauthenticated_suppress)
            }
        }
    }
}

impl RebuildResult {
    /// Write the deterministic P7 rebuild record for this declaration.
    ///
    /// The declaration offset, name and any refusal count belong to the
    /// associated finding, not the rebuild record.
    ///
    /// # Errors
    /// Returns the sink error if the record cannot be written.
    pub fn write_read_result<W: Write + ?Sized>(self, sink: &mut W) -> io::Result<()> {
        head::write_head(sink, 4, 2)?;
        write_option(sink, self.member, |sink, value| {
            head::write_head(sink, 0, value as u64)
        })?;
        let state: &[u8] = match self.state {
            RebuildState::Verified => &[0x81, 1],
            RebuildState::MissingUnit => &[0x82, 2, 0x18, 24],
            RebuildState::BlobLength => &[0x82, 2, 14],
            RebuildState::BlobDigest => &[0x82, 2, 15],
            RebuildState::Refused { .. } => &[0x81, 3],
        };
        sink.write_all(state)
    }
}

impl SignatureCheck {
    /// Write this checked signature as the deterministic P6 result record.
    ///
    /// This reports the existing verification status and does not verify or
    /// authenticate the signature again.
    ///
    /// # Errors
    /// Returns a sink error or an invalid-data error for an unregistered
    /// verification reason.
    pub fn write_read_result<W: Write + ?Sized>(self, sink: &mut W) -> io::Result<()> {
        let (status, reason) = status_fields(self.status)?;
        let uint = |sink: &mut W, value| head::write_head(sink, 0, value);
        head::write_head(sink, 4, 7)?;
        uint(sink, status)?;
        write_option(sink, reason, uint)?;
        uint(sink, self.algorithm)?;
        head::write_bytes(sink, &self.key_id)?;
        uint(sink, self.coverage_first)?;
        uint(sink, self.coverage_end)?;
        sink.write_all(&[0xf4 + u8::from(self.authenticated)])
    }
}

pub(super) fn status_fields(status: SignatureStatus) -> io::Result<(u64, Option<u64>)> {
    let invalid = match status {
        SignatureStatus::Valid => return Ok((1, None)),
        SignatureStatus::Unverified(reason) => {
            let reason = match reason {
                SignatureUnverified::UnknownAlgorithm => 53,
                SignatureUnverified::KeyNotHeld => 54,
            };
            return Ok((3, Some(reason)));
        }
        SignatureStatus::Invalid(reason) => reason,
    };
    let code = match invalid {
        SignatureInvalid::KeyMismatch => 57,
        SignatureInvalid::ValueLength => 58,
        SignatureInvalid::Ed25519(reason) => match reason {
            EncodedVerificationError::NonCanonicalScalar => 59,
            EncodedVerificationError::SmallOrderKey => 60,
            EncodedVerificationError::SmallOrderNonce => 61,
            EncodedVerificationError::EquationFailed => 62,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unregistered Ed25519 verification reason",
                ));
            }
        },
        SignatureInvalid::CompositeClassical => 63,
        SignatureInvalid::CompositePostQuantum => 64,
    };
    Ok((2, Some(code)))
}
