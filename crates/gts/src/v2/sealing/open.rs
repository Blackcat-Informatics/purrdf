// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use super::cipher::KeyMaterial;
use super::{KeyTable, SealAddress, SealError, SealingInputs};
use crate::FastMap;
use crate::v2::read::{Credit, Outcome, Plaintext, Refusal};
use crate::v2::{
    FrameEnvelope, FrameField, FrameType, MalformedReason, ReadFailure, StageTag, WireError,
};
use std::{
    collections::TryReserveError,
    sync::{Arc, LazyLock},
};

pub(in crate::v2) static NO_KEYS: LazyLock<SealingInputs> = LazyLock::new(SealingInputs::default);

pub(in crate::v2) fn envelope_index(frame: &FrameEnvelope<'_>) -> Option<u64> {
    if frame.read_field(FrameField::FrameType).uint().ok()? != FrameType::Sealed as u64 {
        return None;
    }
    let mut f = frame.read_field(FrameField::Content);
    if f.array().ok()? == 0 {
        return None;
    }
    f.uint().ok()
}

/// Failed openings are counted by secret value across key names and segments.
#[derive(Default, Debug)]
pub(in crate::v2) struct OpeningCounts(FastMap<KeyMaterial, u16>);
impl OpeningCounts {
    pub(in crate::v2) fn try_clone(&self) -> Result<Self, TryReserveError> {
        let mut values = FastMap::default();
        values.try_reserve(self.0.len())?;
        values.extend(self.0.iter().map(|(key, count)| (key.clone(), *count)));
        Ok(Self(values))
    }

    /// Open one sealed frame. The key resolution debits tag 1 and the
    /// opening debits tag 2, `8 + ceil(len / 8)` for a ciphertext of `len`
    /// bytes, after the checks that make the opening eligible and before the
    /// decryption, when `credit` is given.
    #[expect(
        clippy::too_many_arguments,
        reason = "the frame, its keys, its address and its credit are each a distinct borrow of the read"
    )]
    pub(in crate::v2) fn open(
        &mut self,
        table: &mut KeyTable<'_>,
        inputs: &SealingInputs,
        opener: &[u8; 32],
        ordinal: u64,
        frame: &FrameEnvelope<'_>,
        body: &[u8],
        mut credit: Option<&mut Credit<'_>>,
    ) -> Result<(u64, Plaintext), ReadFailure> {
        let mut content = frame.read_field(FrameField::Content);
        let at = content.offset();
        content.record(3)?;
        let index = content.uint()?;
        let declared = content.uint()?;
        let sv = content.fixed_bytes()?;
        content.finish()?;
        let violation = if frame.field(FrameField::Storage) != [0x81, 1] {
            Some(MalformedReason::ForbiddenCombination)
        } else if index >= table.len() as u64 {
            Some(MalformedReason::OutOfRange)
        } else if declared != ordinal {
            Some(MalformedReason::SealedOrdinal)
        } else if !super::CIPHERTEXT_LENGTH.contains(&(body.len() as u64)) {
            Some(MalformedReason::OutOfRange)
        } else {
            None
        };
        if let Some(reason) = violation {
            return Err(WireError::new(reason, at).into());
        }
        let Some((id, context, key)) =
            table.resolve(opener, index, inputs, credit.as_deref_mut())?
        else {
            return Err(ReadFailure::SegmentKeyUnavailable);
        };
        let failed = self.0.get_mut(&key.raw);
        if failed.as_deref().is_some_and(|count| *count >= 1024) {
            return Err(ReadFailure::FailedOpenings);
        }
        let address = SealAddress {
            opener,
            key_id: id,
            context,
            index,
            ordinal,
        };
        let mut kept = None;
        let mut cached = None;
        if let Some(credit) = credit {
            credit.debit_operation(
                (StageTag::SealedOpening, opener, id, ordinal),
                8 + (body.len() as u128).div_ceil(8),
            )?;
            cached = credit.opened(opener, id, ordinal).cloned();
            kept = Some(credit);
        }
        let opened = match cached {
            Some(Outcome::Opened(plain)) => Ok(Plaintext::copy_of(plain.as_slice())?),
            Some(Outcome::Refused(Refusal::Aead)) => Err(ReadFailure::Seal(SealError::Aead)),
            Some(Outcome::Refused(Refusal::Commitment)) => {
                Err(ReadFailure::Seal(SealError::Commitment))
            }
            _ => {
                let result = key.open_padded(
                    address,
                    sv,
                    body,
                    kept.as_ref().and_then(|c| c.verification),
                );
                if let Some(credit) = kept {
                    let outcome = match &result {
                        Ok(plain) => Some(Outcome::Opened(Arc::new(Plaintext::copy_of(
                            plain.as_slice(),
                        )?))),
                        Err(ReadFailure::Seal(SealError::Aead)) => {
                            Some(Outcome::Refused(Refusal::Aead))
                        }
                        Err(ReadFailure::Seal(SealError::Commitment)) => {
                            Some(Outcome::Refused(Refusal::Commitment))
                        }
                        Err(_) => None,
                    };
                    if let Some(outcome) = outcome {
                        credit.keep_opened((opener, id, ordinal), outcome)?;
                    }
                }
                result
            }
        };
        match opened {
            Ok(opened) => Ok((index, opened)),
            Err(err @ ReadFailure::Seal(SealError::Aead | SealError::Commitment)) => {
                if let Some(count) = failed {
                    *count += 1;
                } else {
                    self.0.try_reserve(1)?;
                    self.0.insert(key.raw.clone(), 1);
                }
                Err(err)
            }
            Err(e) => Err(e),
        }
    }
}
