// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use super::{Digest, Fields, GEOMETRY_ONE, Geometry, ParityClaim, ParityHistory, ParityTable};
use crate::v2::link::frame_hasher;
use crate::v2::payload::{CandidateRefusal, payload_digest};
use crate::v2::read::{RecoveryDepth, RecoveryFailure};
use crate::v2::{FRAME_FIELDS, FRAME_KIND, FrameType, Item, PayloadBudget, PayloadRefusal};
use purrdf_lex::cbor::DecodeErrorKind;

pub(in crate::v2) struct ParityResumption<'a> {
    pub(in crate::v2) length: usize,
    pub(in crate::v2) payload_end: usize,
    pub(in crate::v2) decoded_length: u64,
    pub(in crate::v2) content_length: u64,
    pub(in crate::v2) payload_length: u64,
    pub(in crate::v2) signatures_length: u64,
    pub(in crate::v2) anchor: Digest,
    pub(in crate::v2) table: ParityTable<'a>,
}

struct Candidate<'a> {
    length: usize,
    payload_end: usize,
    decoded_length: u64,
    content_length: u64,
    payload_length: u64,
    signatures_length: u64,
    identity: &'a [u8],
    identifier: &'a Digest,
    payload: &'a [u8],
    digest: &'a Digest,
    claim: ParityClaim,
    geometry: Geometry,
}

impl<'a> Candidate<'a> {
    fn read(bytes: &'a [u8], history: &ParityHistory) -> Option<Self> {
        let mut fields = Fields::new(bytes);
        fields.record(FRAME_FIELDS as u64).ok()?;
        if fields.uint().ok()? != FRAME_KIND {
            return None;
        }
        let identity_start = fields.offset();
        if fields.uint().ok()? != FrameType::Parity as u64
            || fields.boolean().ok()?
            || !fields.boolean().ok()?
        {
            return None;
        }
        let content_start = fields.offset();
        let claim = ParityClaim::read(&mut fields).ok()?;
        let content_length = u64::try_from(fields.offset() - content_start).ok()?;
        if claim.geometry != GEOMETRY_ONE || history.blocks(claim.first) {
            return None;
        }
        let geometry = Geometry::for_span(claim.first, claim.end)?;
        let decoded_length = fields.uint().ok()?;
        if decoded_length != geometry.payload_length() as u64 {
            return None;
        }
        let digest = fields.fixed_bytes().ok()?;
        let identity = &bytes[identity_start..fields.offset()];
        fields.record(1).ok()?;
        if fields.uint().ok()? != 1 {
            return None;
        }
        let payload_start = fields.offset();
        let payload = fields.bytes().ok()?;
        let payload_length = u64::try_from(fields.offset() - payload_start).ok()?;
        if payload.len() != geometry.payload_length() {
            return None;
        }
        let payload_end = fields.offset();
        let identifier = fields.fixed_bytes().ok()?;
        let signatures_start = fields.offset();
        fields.record(0).ok()?;
        let signatures_length = u64::try_from(fields.offset() - signatures_start).ok()?;
        Some(Self {
            length: fields.offset(),
            payload_end,
            decoded_length,
            content_length,
            payload_length,
            signatures_length,
            identity,
            identifier,
            payload,
            digest,
            claim,
            geometry,
        })
    }
}

impl ParityHistory {
    pub(in crate::v2) fn scan_at<'a>(
        &self,
        bytes: &'a [u8],
        offset: usize,
        budget: &mut PayloadBudget,
        nesting_depth: Option<usize>,
    ) -> Result<Option<ParityResumption<'a>>, RecoveryFailure> {
        let Some(candidate) = Candidate::read(bytes, self) else {
            return Ok(None);
        };
        if let Some(limit) = nesting_depth {
            match Item::first_with_depth(&bytes[..candidate.length], limit) {
                Ok(Some(item)) if item.bytes().len() == candidate.length => {}
                Err(error) if matches!(error.kind(), DecodeErrorKind::Depth { .. }) => {
                    return Err(RecoveryFailure::Depth(RecoveryDepth {
                        offset,
                        limit,
                        cause: error,
                        detection: false,
                    }));
                }
                Ok(_) | Err(_) => return Ok(None),
            }
        }
        let mut hasher: purrdf_hash::blake3::Hasher = frame_hasher(&candidate.claim.anchor);
        hasher.update(candidate.identity);
        if hasher.finalize().as_bytes() != candidate.identifier {
            return Ok(None);
        }
        match budget.charge_parity_candidate(candidate.payload.len() as u64) {
            Ok(()) => {}
            Err(PayloadRefusal::TotalDecoded(requested_total)) => {
                return Err(RecoveryFailure::Capacity(CandidateRefusal {
                    offset,
                    length: candidate.length,
                    requested_total,
                }));
            }
            Err(_) => return Ok(None),
        }
        if &payload_digest(candidate.payload) != candidate.digest {
            return Ok(None);
        }
        Ok(candidate
            .claim
            .read_table(candidate.payload, candidate.geometry, &self.opener)
            .map(|table| ParityResumption {
                length: candidate.length,
                payload_end: candidate.payload_end,
                decoded_length: candidate.decoded_length,
                content_length: candidate.content_length,
                payload_length: candidate.payload_length,
                signatures_length: candidate.signatures_length,
                anchor: candidate.claim.anchor,
                table,
            }))
    }
}
