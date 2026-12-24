// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::num::NonZeroU64;
use std::borrow::Cow;

use purrdf_hash::blake3::Hasher;
use purrdf_lex::cbor::head;

use crate::v2::fields::Fields;
use crate::v2::payload::{STORED_CHECK_LENGTH, ZSTD, compressed_check_field, stored_hasher};
use crate::v2::stored_reference::{Observed, ObservedPayload};

use crate::v2::{
    FrameEnvelope, FrameField, LinkState, PayloadCheck, PayloadDamage, PayloadRefusal,
    PayloadResourceError, PayloadState, REGISTRY_VERSION, ReadFailure, SegmentCheckError,
    StoredState, WireError,
};

#[derive(Clone, Copy, Debug)]
pub(super) enum PayloadMode<'a> {
    Report,
    Archive(&'a dyn crate::v2::stored_reference::PayloadSpool),
}

impl<'a> PayloadMode<'a> {
    pub(super) const fn spool(self) -> Option<&'a dyn crate::v2::stored_reference::PayloadSpool> {
        match self {
            Self::Report => None,
            Self::Archive(spool) => Some(spool),
        }
    }

    pub(super) fn checked(
        self,
        result: Result<PayloadCheck<'_>, PayloadResourceError>,
    ) -> Result<PayloadCheck<'_>, ReadFailure> {
        let checked = result
            .map_err(SegmentCheckError::Payload)
            .map_err(ReadFailure::Segment)?;
        if matches!(self, Self::Archive(_))
            && let PayloadState::Damaged(damage @ PayloadDamage::DecodeFailed(_)) = checked.state
        {
            return Err(ReadFailure::PayloadDamage(damage));
        }
        Ok(checked)
    }
}

/// Check the stored octets as they pass, even after payload retention stops.
#[derive(Debug)]
pub(super) struct StoredBytes {
    codec: NonZeroU64,
    expected: [u8; STORED_CHECK_LENGTH],
    hash: Hasher,
    body: Option<(u64, u64)>,
}

impl StoredBytes {
    pub(super) fn new(storage: &[u8]) -> Option<Self> {
        let (codec, expected) = compressed_check_field(storage)?;
        Some(Self {
            codec,
            expected,
            hash: stored_hasher(codec),
            body: None,
        })
    }

    pub(super) fn receive(&mut self, retained: &[u8], before: u64, bytes: &[u8]) {
        if self.body.is_none() {
            let mut fields = Fields::new(retained);
            if let Ok(length) = fields.argument(head::BYTES) {
                self.body = Some((fields.offset() as u64, length));
            }
        }
        if let Some((start, _)) = self.body {
            let skip = start.saturating_sub(before).min(bytes.len() as u64) as usize;
            self.hash.update(&bytes[skip..]);
        }
    }

    pub(super) fn verdict(&self, registry: NonZeroU64, encoded: u64) -> Option<StoredState> {
        let (start, length) = self.body?;
        if start.checked_add(length) != Some(encoded)
            || (self.codec.get() != ZSTD && registry.get() <= REGISTRY_VERSION)
        {
            return None;
        }
        Some(
            if self.hash.finalize().as_bytes()[..STORED_CHECK_LENGTH] == self.expected {
                StoredState::Matches
            } else {
                StoredState::Mismatch
            },
        )
    }
}

/// The independent payload verdict of a frame waiting for its link witness.
/// Plain bytes stay in the envelope. Decoded bytes keep their existing owner.
#[derive(Debug)]
pub(super) struct PendingPayload {
    stored: Option<StoredState>,
    malformed: Option<WireError>,
    state: State,
    deferred: bool,
}

#[derive(Debug)]
enum State {
    Plain,
    Decoded(Vec<u8>),
    Damaged(PayloadDamage),
    Unchecked(PayloadRefusal),
}

impl PendingPayload {
    pub(super) fn deferred(checked: PayloadCheck<'_>) -> Self {
        Self {
            deferred: true,
            ..Self::save(checked)
        }
    }

    /// The link and prefix now stand. Check any deferred depth and, on
    /// a final break, discard precedence based on interpreting content.
    pub(super) fn settled_refusal(
        &self,
        frame: &FrameEnvelope<'_>,
        wire: crate::v2::payload::PayloadWire<'_>,
        budget: &crate::v2::PayloadBudget,
    ) -> Result<Option<Self>, ReadFailure> {
        if (self.deferred || wire.link == Some(LinkState::Broken))
            && let Some(bytes) = self.verified_bytes(frame)?
            && matches!(
                frame
                    .refuse_nesting(PayloadState::Verified(Cow::Borrowed(bytes)), wire, budget)
                    .map_err(SegmentCheckError::Payload)
                    .map_err(ReadFailure::Segment)?,
                PayloadState::Unchecked(_)
            )
        {
            return Ok(Some(Self {
                stored: self.stored,
                malformed: self.malformed,
                state: State::Unchecked(PayloadRefusal::NestingDepth),
                deferred: false,
            }));
        }
        Ok(None)
    }

    pub(super) fn after_prefix(
        mut self,
        frame: &FrameEnvelope<'_>,
        registry: NonZeroU64,
        budget: &crate::v2::PayloadBudget,
    ) -> Result<Self, ReadFailure> {
        if let Some(refusal) = self.settled_refusal(frame, frame.payload_wire(registry), budget)? {
            return Ok(refusal);
        }
        self.deferred = false;
        Ok(self)
    }
    pub(super) fn save(checked: PayloadCheck<'_>) -> Self {
        let state = match checked.state {
            PayloadState::Verified(Cow::Borrowed(_)) => State::Plain,
            PayloadState::Verified(Cow::Owned(bytes)) => State::Decoded(bytes),
            PayloadState::Damaged(cause) => State::Damaged(cause),
            PayloadState::Unchecked(refusal) => State::Unchecked(refusal),
        };
        Self {
            stored: checked.stored,
            malformed: checked.malformed,
            deferred: false,
            state,
        }
    }

    pub(super) fn restore<'a>(
        self,
        frame: &FrameEnvelope<'a>,
    ) -> Result<PayloadCheck<'a>, WireError> {
        let state = match self.state {
            State::Plain => PayloadState::Verified(Cow::Borrowed(
                frame.read_field(FrameField::Payload).bytes()?,
            )),
            State::Decoded(bytes) => PayloadState::Verified(Cow::Owned(bytes)),
            State::Damaged(cause) => PayloadState::Damaged(cause),
            State::Unchecked(refusal) => PayloadState::Unchecked(refusal),
        };
        Ok(PayloadCheck {
            stored: self.stored,
            malformed: self.malformed,
            state,
        })
    }

    pub(super) fn verified_bytes<'a>(
        &'a self,
        frame: &FrameEnvelope<'a>,
    ) -> Result<Option<&'a [u8]>, WireError> {
        match &self.state {
            State::Plain => frame.read_field(FrameField::Payload).bytes().map(Some),
            State::Decoded(bytes) => Ok(Some(bytes)),
            State::Damaged(_) | State::Unchecked(_) => Ok(None),
        }
    }

    /// Borrow the checked predecessor until the witness survives recovery.
    pub(super) fn target<'a>(
        &'a self,
        envelope: &'a FrameEnvelope<'a>,
        link: LinkState,
        malformed: bool,
    ) -> Result<Observed<'a, 'a>, WireError> {
        Ok(Observed {
            envelope,
            malformed: malformed || self.malformed.is_some(),
            link,
            payload: ObservedPayload::from_verdict(self.verdict(), self.verified_bytes(envelope)?),
        })
    }

    pub(super) const fn verdict(&self) -> super::result::PayloadVerdict {
        use super::result::PayloadVerdict;
        match &self.state {
            State::Plain | State::Decoded(_) => PayloadVerdict::Verified,
            State::Unchecked(reason) => PayloadVerdict::Unchecked(*reason),
            State::Damaged(damage) => PayloadVerdict::damaged(damage),
        }
    }

    pub(super) const fn stored(&self) -> Option<StoredState> {
        self.stored
    }

    pub(super) const fn malformed(&self) -> Option<WireError> {
        self.malformed
    }

    pub(super) const fn parity_payload(&self) -> crate::v2::parity::ParityPayload {
        use crate::v2::parity::ParityPayload;
        match self.state {
            State::Plain | State::Decoded(_) => ParityPayload::Verified,
            State::Damaged(_) => ParityPayload::Damaged,
            State::Unchecked(refusal) => ParityPayload::Unchecked(refusal),
        }
    }
}
