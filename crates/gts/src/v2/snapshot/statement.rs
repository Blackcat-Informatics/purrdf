// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::io::{self, Write};

use purrdf_lex::cbor::head;

use super::ProjectionVariant;
use super::authority::{AuthorityRejection, Digest};
use super::trust::{
    CertifiedDerivation, DerivationScope, LAST_FAMILY, SelectedSnapshot, supported_families,
};
use crate::v2::fields::Fields;
use crate::v2::{MalformedReason, WireError};

const DERIVATION: &str = "gts2 snapshot derivation";
const CHECKPOINT: &str = "gts2 snapshot checkpoint";

/// Selection of one public source state for a numbered release of a history.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PublicCheckpoint {
    /// History whose releases this authority selects.
    pub history: Digest,
    /// Release number supplied by the publisher.
    pub release: u64,
    /// P3 effective state identifier selected for this release.
    pub state: Digest,
}

/// A public assertion that can be signed under the current segment opener.
#[derive(Clone, Copy, Debug)]
pub enum SnapshotAssertion<'a> {
    /// The selected layout matches its independently reconstructed projection.
    Derivation(CertifiedDerivation<'a>),
    /// This release selects the named state in a public history.
    Checkpoint(PublicCheckpoint),
}

#[derive(Debug)]
pub(super) enum Statement<'a> {
    Derivation(SelectedSnapshot<'a>),
    Checkpoint(PublicCheckpoint),
}

fn singleton(fields: &mut Fields<'_>) -> Result<(), WireError> {
    fields.record(1)?;
    fields.fixed_uint(1, MalformedReason::UnregisteredValue)
}

fn state_name(fields: &mut Fields<'_>) -> Result<Digest, WireError> {
    fields.record(2)?;
    fields.fixed_uint(1, MalformedReason::UnregisteredValue)?;
    fields.fixed_bytes().copied()
}

fn read_derivation<'a>(
    fields: &mut Fields<'a>,
    history: Digest,
    audience: Option<&Digest>,
) -> Result<SelectedSnapshot<'a>, AuthorityRejection> {
    let state = state_name(fields)?;
    fields.record(2)?;
    fields.fixed_uint(1, MalformedReason::UnregisteredValue)?;
    let projection =
        ProjectionVariant::from_code(fields.uint()?).ok_or(AuthorityRejection::Binding)?;
    if let Some(expected) = audience {
        fields.record(2)?;
        fields.fixed_uint(2, MalformedReason::UnregisteredValue)?;
        if fields.fixed_bytes::<32>()? != expected {
            return Err(AuthorityRejection::Binding);
        }
    } else {
        singleton(fields)?;
    }
    singleton(fields)?; // Complete projection.
    fields.record(3)?;
    fields.fixed_uint(1, MalformedReason::UnregisteredValue)?;
    let count = fields.array()?;
    if !(6..=u64::from(LAST_FAMILY) + 1).contains(&count) {
        return Err(AuthorityRejection::Binding);
    }
    let start = fields.remaining();
    for _ in 0..count {
        if fields.uint()? > u64::from(LAST_FAMILY) {
            return Err(AuthorityRejection::Binding);
        }
    }
    // Registered codes 0 through 10 each occupy exactly one deterministic CBOR byte.
    let families = &start[..start.len() - fields.remaining().len()];
    if !supported_families(families) {
        return Err(AuthorityRejection::Binding);
    }
    fields.record(0)?; // No required extensions in revision one.
    let (quad_count, dataset) = fields.count_and_digest()?;
    Ok(SelectedSnapshot {
        scope: DerivationScope {
            history,
            projection,
            layout_revision: 1,
            families,
        },
        state,
        quad_count,
        dataset: *dataset,
        manifest: *fields.fixed_bytes()?,
    })
}

pub(super) fn parse_body<'a>(
    body: &'a [u8],
    audience: Option<&Digest>,
) -> Result<(Digest, Statement<'a>), AuthorityRejection> {
    let mut fields = Fields::new(body);
    let count = fields.array()?;
    let purpose = fields.text()?;
    fields.fixed_uint(1, MalformedReason::UnregisteredValue)?;
    let signer = *fields.fixed_bytes()?;
    let history = *fields.fixed_bytes()?;
    let statement = match (purpose, count, audience) {
        (DERIVATION, 11, None) | ("gts2 recipient snapshot derivation", 11, Some(_)) => {
            Statement::Derivation(read_derivation(&mut fields, history, audience)?)
        }
        (CHECKPOINT, 7, None) => {
            let release = fields.uint()?;
            singleton(&mut fields)?;
            Statement::Checkpoint(PublicCheckpoint {
                history,
                release,
                state: state_name(&mut fields)?,
            })
        }
        _ => return Err(AuthorityRejection::RoleOrRevision),
    };
    fields.finish()?;
    Ok((signer, statement))
}

/// Return the embedded P6 issuer of one complete deterministic public authority statement.
/// The input is the statement body inside the native authority role.
///
/// # Errors
/// Rejects an unknown or malformed statement, scope or capability.
pub fn authority_statement_issuer(body: &[u8]) -> Result<[u8; 32], AuthorityRejection> {
    if body.len() > super::authority::MAX_AUTHORITY_FRAME {
        return Err(AuthorityRejection::FrameSize(body.len()));
    }
    parse_body(body, None).map(|(issuer, _)| issuer)
}

fn write_prefix(
    out: &mut impl Write,
    count: u64,
    purpose: &str,
    signer: &Digest,
    history: &Digest,
) -> io::Result<()> {
    head::write_head(out, head::ARRAY, count)?;
    head::write_text(out, purpose)?;
    head::write_head(out, head::UNSIGNED, 1)?;
    head::write_bytes(out, signer)?;
    head::write_bytes(out, history)
}

fn write_state(out: &mut impl Write, state: &Digest) -> io::Result<()> {
    out.write_all(&[0x82, 1])?;
    head::write_bytes(out, state)
}

impl CertifiedDerivation<'_> {
    /// Encode the revision-one statement for the actual P6 signer's identifier.
    /// All advertised families were included in the trusted local reconstruction.
    ///
    /// # Errors
    /// Propagates the destination's write failure.
    pub fn write_statement(&self, signer: &Digest, out: &mut impl Write) -> io::Result<()> {
        let selected = &self.0;
        write_prefix(out, 11, DERIVATION, signer, &selected.scope.history)?;
        write_state(out, &selected.state)?;
        out.write_all(&[0x82, 1, selected.scope.projection.code()])?;
        out.write_all(&[0x81, 1, 0x81, 1])?; // Public audience and complete projection.
        out.write_all(&[0x83, 1])?; // Layout revision one.
        head::write_head(out, head::ARRAY, selected.scope.families.len() as u64)?;
        out.write_all(selected.scope.families)?; // Each registered family is a one-byte uint.
        out.write_all(&[0x80, 0x82])?; // No required extensions, then dataset pair.
        head::write_head(out, head::UNSIGNED, selected.quad_count)?;
        head::write_bytes(out, &selected.dataset)?;
        head::write_bytes(out, &selected.manifest)
    }
}

impl PublicCheckpoint {
    /// Encode this public release selection for the actual P6 signer's identifier.
    ///
    /// # Errors
    /// Propagates the destination's write failure.
    pub fn write_statement(&self, signer: &Digest, out: &mut impl Write) -> io::Result<()> {
        write_prefix(out, 7, CHECKPOINT, signer, &self.history)?;
        head::write_head(out, head::UNSIGNED, self.release)?;
        out.write_all(&[0x81, 1])?;
        write_state(out, &self.state)
    }
}
