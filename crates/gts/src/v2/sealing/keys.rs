// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P8 §4.4 caller inputs. Validation precedes reading any container bytes.

use super::{RecipientSecretKey, SegmentKey};
use crate::FastMap;
use crate::v2::StageTag;
use crate::v2::read::{Credit, ReadStop};
use std::collections::TryReserveError;

/// One directly provisioned key with an independently assigned public identifier.
pub struct SegmentInput<'a> {
    /// Independent key identifier.
    pub id: [u8; 32],
    /// Uniform secret input.
    pub key: &'a [u8; 32],
}
impl std::fmt::Debug for SegmentInput<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SegmentInput")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

/// A recipient identity and the seed the caller holds for it.
pub struct RecipientInput<'a> {
    /// Key-wrap suite code to validate.
    pub suite: u64,
    /// Claimed P8 identifier, checked against the derived public key.
    pub id: [u8; 32],
    /// X-Wing decapsulation seed.
    pub seed: &'a [u8; 32],
}
impl std::fmt::Debug for RecipientInput<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecipientInput")
            .field("id", &self.id)
            .field("suite", &self.suite)
            .finish_non_exhaustive()
    }
}

/// Exact interface refusal reasons defined by P8.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputRefusal {
    /// A segment key identifier repeated.
    DuplicateSegmentKey,
    /// A recipient suite and identifier repeated.
    DuplicateRecipientKey,
    /// An unregistered suite or a mismatched derived recipient identifier.
    RecipientKeyMismatch,
}
/// Refusal of caller key material before any read.
#[derive(Debug)]
#[non_exhaustive]
pub enum InputError {
    /// Index in the applicable caller-supplied list.
    Refused {
        /// First violated input rule.
        reason: InputRefusal,
        /// Zero-based entry index.
        index: usize,
    },
    /// The host refused storage for supplied keys.
    Allocation(TryReserveError),
}
thin_rust_error::variant_from!(InputError {Allocation(TryReserveError)});

impl InputRefusal {
    const fn code(self) -> &'static str {
        match self {
            Self::DuplicateSegmentKey => "duplicate_segment_key",
            Self::DuplicateRecipientKey => "duplicate_recipient_key",
            Self::RecipientKeyMismatch => "recipient_key_mismatch",
        }
    }
}
impl std::fmt::Display for InputError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused { reason, index } => {
                write!(f, "sealing input entry {index} failed ({})", reason.code())
            }
            Self::Allocation(cause) => cause.fmt(f),
        }
    }
}
impl std::error::Error for InputError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Allocation(cause) => Some(cause),
            Self::Refused { .. } => None,
        }
    }
}
impl thin_rust_error::StructuredError for InputError {
    thin_rust_error::error_visit! {
        Refused { reason, index } => "gts-v2-sealing-input-refused" {
            "reason" => Code(reason.code()), "index" => Unsigned(*index as u128),
        },
        Allocation(cause) => "gts-v2-sealing-input-allocation" { "cause" => Cause(cause) },
    }
}

/// Checked caller material. Each named recipient key is expanded once.
#[derive(Default)]
pub struct SealingInputs {
    pub(super) direct: FastMap<[u8; 32], SegmentKey>,
    pub(super) recipients: FastMap<[u8; 32], RecipientSecretKey>,
    /// The deterministic encoding length of each offered segment entry, in
    /// caller order, for the key-input schedule.
    offered_segments: Vec<u64>,
    /// The same for each offered recipient entry.
    offered_recipients: Vec<u64>,
}
purrdf_hash::debug_non_exhaustive!(SealingInputs {});
impl SealingInputs {
    pub(in crate::v2) fn offers_keys(&self) -> bool {
        !self.direct.is_empty() || !self.recipients.is_empty()
    }
    /// Validate segment entries in input order, then recipient entries in input order.
    /// # Errors
    /// Reports the first duplicate or mismatched key with its list index, or an allocation failure.
    pub fn new(
        segments: &[SegmentInput<'_>],
        recipients: &[RecipientInput<'_>],
    ) -> Result<Self, InputError> {
        let mut inputs = Self::default();
        // `[key_id, segment_key]`: an array head and two 32-byte strings.
        inputs.offered_segments.try_reserve(segments.len())?;
        inputs
            .offered_segments
            .extend(segments.iter().map(|_| 1 + 2 * (2 + 32)));
        // `[suite, key_id, seed]`: the registered suite is a one-byte head.
        inputs.offered_recipients.try_reserve(recipients.len())?;
        inputs.offered_recipients.extend(
            recipients.iter().map(|entry| {
                1 + purrdf_lex::cbor::head::head_len(entry.suite) as u64 + 2 * (2 + 32)
            }),
        );
        for (index, entry) in segments.iter().enumerate() {
            if inputs.direct.contains_key(&entry.id) {
                return Err(InputError::Refused {
                    reason: InputRefusal::DuplicateSegmentKey,
                    index,
                });
            }
            inputs.direct.try_reserve(1)?;
            inputs
                .direct
                .insert(entry.id, SegmentKey::from_bytes(*entry.key));
        }
        for (index, entry) in recipients.iter().enumerate() {
            if entry.suite == 1 && inputs.recipients.contains_key(&entry.id) {
                return Err(InputError::Refused {
                    reason: InputRefusal::DuplicateRecipientKey,
                    index,
                });
            }
            if entry.suite != 1 {
                return Err(InputError::Refused {
                    reason: InputRefusal::RecipientKeyMismatch,
                    index,
                });
            }
            let held = RecipientSecretKey::from_seed(entry.seed);
            if held.public_key().identifier() != entry.id {
                return Err(InputError::Refused {
                    reason: InputRefusal::RecipientKeyMismatch,
                    index,
                });
            }
            inputs.recipients.try_reserve(1)?;
            inputs.recipients.insert(entry.id, held);
        }
        Ok(inputs)
    }

    /// The caller key-input schedule for the segment and recipient lists these
    /// inputs were built from: for each list in caller order the scan and
    /// ordering debits, then for each recipient entry the derivation and
    /// identifier of its public key, `64 + ceil(32 / 8)`. A direct segment key
    /// needs no primitive charge. A list that holds a duplicate or a
    /// mismatched entry never becomes an input, so every entry here is the
    /// first of its kind and derives.
    ///
    /// # Errors
    /// The stop of a failed debit or an observed signal.
    pub(in crate::v2) fn debit_key_inputs(&self, credit: &mut Credit<'_>) -> Result<(), ReadStop> {
        let stage = StageTag::KeyInputValidation;
        credit.debit_list(&self.offered_segments, stage)?;
        credit.debit_list(&self.offered_recipients, stage)?;
        for _ in &self.offered_recipients {
            credit.debit(64 + 32u128.div_ceil(8), stage)?;
            #[cfg(test)]
            credit.name_last_debit("recipient_key_derivation");
        }
        Ok(())
    }
}
