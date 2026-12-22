// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Same-segment payload references (P1 §3.1a): the eligibility of a frame
//! type and the direct payload store a reader keeps for one segment
//! (P7 §3.8).
//!
//! A reference names its target by ordinary position: the number of
//! ordinary frames of the segment before the target, the opener and every
//! transparent frame excluded. A reader records each ordinary frame of a
//! segment that can hold references at the position it took, and a
//! referring frame looks up only positions before its own.

use core::num::NonZeroU64;
use std::borrow::Cow;

use super::forward::PayloadVerdict;
use super::{
    FrameEnvelope, FrameField, LinkState, PayloadRefusal, PayloadResourceError, PayloadState,
};

/// Whether a frame type may refer to, or be the target of, a payload
/// reference: types 1 through 11 and 13 (P1-40a).
pub(super) const fn eligible_type(code: u64) -> bool {
    matches!(code, 1..=11 | 13)
}

/// Whether a segment of this registry version can hold references.
pub(super) fn registry_allows(registry: NonZeroU64) -> bool {
    registry >= super::snapshot::transport::REGISTRY
}

/// Scratch shared by a blob archive's direct targets and recipe replay.
pub(super) trait PayloadSpool: Sync + std::fmt::Debug {
    fn append(&self, bytes: &[u8]) -> Result<u64, PayloadResourceError>;
    fn read(&self, offset: u64, bytes: &mut [u8]) -> std::io::Result<()>;
}

/// What a reader holds at an ordinary position for a reference to use.
#[derive(Clone, Copy)]
pub(super) enum TargetLookup<'t> {
    /// The verified decoded bytes of an eligible direct target.
    Verified(&'t [u8]),
    /// Decoded bytes retained on the blob archive's seekable spool.
    Spooled {
        spool: &'t dyn PayloadSpool,
        offset: u64,
        length: usize,
    },
    /// An otherwise eligible target whose payload was left unchecked.
    Unchecked(PayloadRefusal),
    /// No eligible target: missing, current or later, another type, a
    /// reference, an ill-formed envelope, an unlinked frame or a damaged
    /// payload.
    Failed,
}

/// The earlier ordinary frames of a segment, as a payload check sees them.
pub(super) trait ReferenceTargets {
    /// The target at `position` for a referring frame of type `frame_type`.
    fn lookup(&self, position: u64, frame_type: u64) -> TargetLookup<'_>;
}

/// The one target a range read resolved for a reference (P7 §3.9).
pub(super) struct OneTarget<'t> {
    /// The target's ordinary position.
    pub(super) position: u64,
    /// The target's frame type.
    pub(super) frame_type: u64,
    /// The target's locally verified decoded bytes.
    pub(super) bytes: &'t [u8],
}

impl ReferenceTargets for OneTarget<'_> {
    fn lookup(&self, position: u64, frame_type: u64) -> TargetLookup<'_> {
        if position == self.position && frame_type == self.frame_type {
            TargetLookup::Verified(self.bytes)
        } else {
            TargetLookup::Failed
        }
    }
}

/// A check with no earlier frames in view: every reference fails.
pub(super) struct NoTargets;

impl ReferenceTargets for NoTargets {
    fn lookup(&self, _: u64, _: u64) -> TargetLookup<'_> {
        TargetLookup::Failed
    }
}

#[derive(Debug)]
enum Entry<'a> {
    Failed,
    Direct {
        frame_type: u64,
        bytes: Cow<'a, [u8]>,
    },
    Spooled {
        frame_type: u64,
        offset: u64,
        length: usize,
    },
    Unchecked {
        frame_type: u64,
        refusal: PayloadRefusal,
    },
}

impl Entry<'_> {
    fn lookup<'s>(
        &'s self,
        frame_type: u64,
        spool: Option<&'s dyn PayloadSpool>,
    ) -> TargetLookup<'s> {
        match self {
            Self::Direct {
                frame_type: target,
                bytes,
            } if *target == frame_type => TargetLookup::Verified(bytes),
            Self::Spooled {
                frame_type: target,
                offset,
                length,
            } if *target == frame_type => {
                spool.map_or(TargetLookup::Failed, |spool| TargetLookup::Spooled {
                    spool,
                    offset: *offset,
                    length: *length,
                })
            }
            Self::Unchecked {
                frame_type: target,
                refusal,
            } if *target == frame_type => TargetLookup::Unchecked(*refusal),
            _ => TargetLookup::Failed,
        }
    }
}

/// The payload of a checked frame, as the store keeps it.
#[derive(Clone, Copy)]
pub(super) enum ObservedPayload<'s, 'a> {
    /// Verified bytes that borrow the input.
    Input(&'a [u8]),
    /// Verified bytes the reader decoded.
    Decoded(&'s [u8]),
    /// A payload left unchecked.
    Unchecked(PayloadRefusal),
    /// A damaged payload.
    Damaged,
}

impl<'s, 'a> ObservedPayload<'s, 'a> {
    /// The payload of a checked state.
    pub(super) fn of(state: &'s PayloadState<'a>) -> Self {
        match state {
            PayloadState::Verified(Cow::Borrowed(bytes)) => Self::Input(bytes),
            PayloadState::Verified(Cow::Owned(bytes)) => Self::Decoded(bytes),
            PayloadState::Unchecked(refusal) => Self::Unchecked(*refusal),
            PayloadState::Damaged(_) => Self::Damaged,
        }
    }

    /// The payload of a forward verdict and its verified bytes.
    pub(super) const fn from_verdict(verdict: PayloadVerdict, bytes: Option<&'s [u8]>) -> Self {
        match (verdict, bytes) {
            (PayloadVerdict::Verified, Some(bytes)) => Self::Decoded(bytes),
            (PayloadVerdict::Unchecked(refusal), _) => Self::Unchecked(refusal),
            _ => Self::Damaged,
        }
    }
}

/// The P1 §3.1a facts of one checked ordinary frame that decide whether a
/// later reference can use it.
pub(super) struct Observed<'s, 'a> {
    /// The frame's envelope.
    pub(super) envelope: &'s FrameEnvelope<'s>,
    /// Whether the envelope has a `malformed_value`.
    pub(super) malformed: bool,
    /// The frame's final link state.
    pub(super) link: LinkState,
    /// The frame's payload.
    pub(super) payload: ObservedPayload<'s, 'a>,
}

impl<'s, 'a> Observed<'s, 'a> {
    /// The eligible type and payload of a frame a reference may target, or
    /// `None` for a frame no reference can use.
    fn judge(&self) -> Option<(u64, ObservedPayload<'s, 'a>)> {
        let frame_type = self
            .envelope
            .read_field(FrameField::FrameType)
            .uint()
            .ok()?;
        let storage = self.envelope.field(FrameField::Storage);
        // A well-formed `stored_plain` or `stored_compressed` alternative.
        let direct = storage == [0x81, 1] || storage.starts_with(&[0x83, 2]);
        (!self.malformed
            && direct
            && eligible_type(frame_type)
            && matches!(self.link, LinkState::Linked | LinkState::Healed)
            && !matches!(self.payload, ObservedPayload::Damaged))
        .then_some((frame_type, self.payload))
    }
}

/// The direct payload store of one segment (P7 §3.8): one entry per
/// ordinary position from `start`, holding the verified direct bytes until
/// the segment ends. A store for a segment that cannot hold references
/// records nothing.
#[derive(Debug)]
pub(super) struct DirectPayloads<'a> {
    enabled: bool,
    start: u64,
    entries: Vec<Entry<'a>>,
}

/// A store that records and resolves nothing.
pub(super) static NO_PAYLOADS: DirectPayloads<'static> = DirectPayloads {
    enabled: false,
    start: 0,
    entries: Vec::new(),
};

impl<'a> DirectPayloads<'a> {
    /// An empty store for a segment of the given registry version, whose
    /// first recorded ordinary position is `start`.
    pub(super) fn new(registry: NonZeroU64, start: u64) -> Self {
        Self {
            enabled: registry_allows(registry),
            start,
            entries: Vec::new(),
        }
    }

    /// The first ordinary position after the recorded ones.
    pub(super) fn end(&self) -> u64 {
        self.start + self.entries.len() as u64
    }

    fn entry(&self, position: u64) -> Option<&Entry<'a>> {
        let index = usize::try_from(position.checked_sub(self.start)?).ok()?;
        self.entries.get(index)
    }

    /// The view of a frame at ordinary position `current`: only earlier
    /// positions resolve.
    pub(super) const fn before(&self, current: u64) -> Before<'_, 'a> {
        Before {
            base: None,
            settled: None,
            store: self,
            spool: None,
            current,
        }
    }

    /// Record `entry` at `position`. A frame recorded again at a position
    /// already held displaces that entry and every later one, as after
    /// resynchronization; a gap is held by failed entries.
    fn put(&mut self, position: u64, entry: Entry<'a>) -> Result<(), PayloadResourceError> {
        let Some(offset) = position
            .checked_sub(self.start)
            .and_then(|offset| usize::try_from(offset).ok())
        else {
            return Ok(());
        };
        self.entries.truncate(offset);
        self.entries
            .try_reserve(offset + 1 - self.entries.len())
            .map_err(PayloadResourceError::Reserve)?;
        self.entries.resize_with(offset, || Entry::Failed);
        self.entries.push(entry);
        Ok(())
    }

    /// Record a checked ordinary frame at `position`, borrowing its verified
    /// bytes where they borrow the input.
    ///
    /// # Errors
    /// Returns a host refusal when the store cannot grow or copy decoded
    /// bytes.
    pub(super) fn record(
        &mut self,
        position: u64,
        frame: &Observed<'_, 'a>,
    ) -> Result<(), PayloadResourceError> {
        if !self.enabled {
            return Ok(());
        }
        let entry = match frame.judge() {
            None | Some((_, ObservedPayload::Damaged)) => Entry::Failed,
            Some((frame_type, ObservedPayload::Unchecked(refusal))) => Entry::Unchecked {
                frame_type,
                refusal,
            },
            Some((frame_type, ObservedPayload::Input(bytes))) => Entry::Direct {
                frame_type,
                bytes: Cow::Borrowed(bytes),
            },
            Some((frame_type, ObservedPayload::Decoded(bytes))) => Entry::Direct {
                frame_type,
                bytes: Cow::Owned(copy(bytes)?),
            },
        };
        self.put(position, entry)
    }
}

impl DirectPayloads<'static> {
    /// Keep checked direct payloads at their ordinary position. Blob extraction
    /// shares its spool with direct chunks and blobs.
    ///
    /// # Errors
    /// Returns a host refusal when the store cannot grow or copy the bytes.
    pub(super) fn record_owned(
        &mut self,
        position: u64,
        frame: &Observed<'_, '_>,
        spool: Option<&dyn PayloadSpool>,
    ) -> Result<(), PayloadResourceError> {
        if !self.enabled {
            return Ok(());
        }
        let entry = match frame.judge() {
            None | Some((_, ObservedPayload::Damaged)) => Entry::Failed,
            Some((frame_type, ObservedPayload::Unchecked(refusal))) => Entry::Unchecked {
                frame_type,
                refusal,
            },
            Some((frame_type, ObservedPayload::Input(bytes) | ObservedPayload::Decoded(bytes))) => {
                if let Some(spool) = spool
                    && (frame_type == super::FrameType::Chunk as u64
                        || frame_type == super::FrameType::Blob as u64)
                {
                    let offset = spool.append(bytes)?;
                    Entry::Spooled {
                        frame_type,
                        offset,
                        length: bytes.len(),
                    }
                } else {
                    Entry::Direct {
                        frame_type,
                        bytes: Cow::Owned(copy(bytes)?),
                    }
                }
            }
        };
        self.put(position, entry)
    }

    /// A store continuing this one at its end, for a reader that extends
    /// the segment on a provisional path; its view reads through
    /// [`Self::layered`].
    pub(super) fn continuation(&self) -> Self {
        Self {
            enabled: self.enabled,
            start: self.end(),
            entries: Vec::new(),
        }
    }
}

impl<'a> DirectPayloads<'a> {
    /// The view of a frame at ordinary position `current` over `base`
    /// followed by this continuation of it.
    pub(super) const fn layered<'s>(&'s self, base: &'s Self, current: u64) -> Before<'s, 'a> {
        Before {
            base: Some(base),
            settled: None,
            store: self,
            spool: None,
            current,
        }
    }

    /// The view of a frame at ordinary position `current` in a repair run
    /// (P5 §7.2): this run's own verified targets, and the targets of `base`
    /// that `settled` leaves unchanged.
    pub(super) const fn repair_view<'s>(
        &'s self,
        base: &'s Self,
        settled: &'s SettledTargets,
        current: u64,
    ) -> Before<'s, 'a> {
        Before {
            base: Some(base),
            settled: Some(settled),
            store: self,
            spool: None,
            current,
        }
    }
}

/// The original ordinary positions that earlier repair runs leave in place:
/// outside every run, and before the first run whose repaired bytes hold a
/// different number of ordinary frames than the original items they replace,
/// which moves every later coordinate.
#[derive(Default)]
pub(super) struct SettledTargets {
    shifted_from: Option<u64>,
    runs: Vec<core::ops::Range<u64>>,
}

impl SettledTargets {
    /// Record a run over original ordinary positions `span`; `preserved`
    /// states that its repaired bytes hold exactly as many ordinary frames.
    /// Runs arrive in position order.
    pub(super) fn record(
        &mut self,
        span: core::ops::Range<u64>,
        preserved: bool,
    ) -> Result<(), std::collections::TryReserveError> {
        if !preserved && self.shifted_from.is_none() {
            self.shifted_from = Some(span.start);
        }
        purrdf_lex::walk::try_push(&mut self.runs, span)
    }

    pub(super) fn holds(&self, position: u64) -> bool {
        if self.shifted_from.is_some_and(|from| position >= from) {
            return false;
        }
        let after = self.runs.partition_point(|run| run.end <= position);
        self.runs.get(after).is_none_or(|run| run.start > position)
    }
}

/// The targets a frame at one ordinary position can use.
#[derive(Clone, Copy)]
pub(super) struct Before<'s, 'a> {
    base: Option<&'s DirectPayloads<'a>>,
    /// The base positions that resolve; every one when absent.
    settled: Option<&'s SettledTargets>,
    store: &'s DirectPayloads<'a>,
    spool: Option<&'s dyn PayloadSpool>,
    current: u64,
}

impl<'s> Before<'s, '_> {
    pub(super) const fn with_spool(mut self, spool: Option<&'s dyn PayloadSpool>) -> Self {
        self.spool = spool;
        self
    }
}

/// Include a preceding frame whose delivery waits for the result of a
/// recovery scan. The payload checks of the next frame precede that scan.
/// Borrow the target without committing it to the segment or spool.
pub(super) struct WithHeld<'s, 'a> {
    pub(super) earlier: Before<'s, 'a>,
    pub(super) held: Option<Observed<'s, 's>>,
}

impl ReferenceTargets for WithHeld<'_, '_> {
    fn lookup(&self, position: u64, frame_type: u64) -> TargetLookup<'_> {
        if let Some(frame) = &self.held
            && Some(position) == self.earlier.current.checked_sub(1)
        {
            return match frame.judge() {
                Some((kind, ObservedPayload::Decoded(bytes) | ObservedPayload::Input(bytes)))
                    if kind == frame_type =>
                {
                    TargetLookup::Verified(bytes)
                }
                Some((kind, ObservedPayload::Unchecked(reason))) if kind == frame_type => {
                    TargetLookup::Unchecked(reason)
                }
                _ => TargetLookup::Failed,
            };
        }
        self.earlier.lookup(position, frame_type)
    }
}

impl ReferenceTargets for Before<'_, '_> {
    fn lookup(&self, position: u64, frame_type: u64) -> TargetLookup<'_> {
        if position >= self.current {
            return TargetLookup::Failed;
        }
        let entry = if position >= self.store.start {
            self.store.entry(position)
        } else if self.settled.is_none_or(|settled| settled.holds(position)) {
            self.base.and_then(|base| base.entry(position))
        } else {
            None
        };
        entry.map_or(TargetLookup::Failed, |entry| {
            entry.lookup(frame_type, self.spool)
        })
    }
}

pub(super) fn copy(bytes: &[u8]) -> Result<Vec<u8>, PayloadResourceError> {
    let mut owned = Vec::new();
    owned
        .try_reserve_exact(bytes.len())
        .map_err(PayloadResourceError::Reserve)?;
    owned.extend_from_slice(bytes);
    Ok(owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v2::Item;

    /// A repaired direct target whose envelope is malformed is not a reference
    /// target, and the same target with a wire-valid envelope is admitted.
    #[test]
    fn a_malformed_envelope_is_refused_as_a_reference_target() {
        let bytes: &[u8] = include_bytes!("../../tests/fixtures/v2/P5/parity-base.bin");
        let mut rest = bytes;
        let target = loop {
            let Some(item) = Item::first(rest).unwrap() else {
                panic!("the fixture holds no direct payload a reference may target");
            };
            let Some(envelope) = item.frame().unwrap() else {
                rest = &rest[item.bytes().len()..];
                continue;
            };
            let wire_valid = Observed {
                envelope: &envelope,
                malformed: false,
                link: LinkState::Linked,
                payload: ObservedPayload::Decoded(&[]),
            };
            if wire_valid.judge().is_some() {
                break envelope;
            }
            rest = &rest[item.bytes().len()..];
        };
        let malformed = Observed {
            envelope: &target,
            malformed: true,
            link: LinkState::Linked,
            payload: ObservedPayload::Decoded(&[]),
        };
        assert!(malformed.judge().is_none());
    }
}
