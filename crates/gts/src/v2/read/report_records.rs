// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::io::{self, Write};

use purrdf_ed25519::EncodedVerificationError;
use purrdf_lex::cbor::head;

use crate::v2::fields::write_option;
use crate::v2::{
    RebuildResult, RebuildState, SignatureCheck, SignatureInvalid, SignatureStatus,
    SignatureUnverified,
};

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

fn status_fields(status: SignatureStatus) -> io::Result<(u64, Option<u64>)> {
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
