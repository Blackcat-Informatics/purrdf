// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Segment-local P8 key table and lazy recipient resolution.

use super::{SealingInputs, SegmentKey, WrapError, WrappedKey};
use crate::v2::fields::{Fields, copy_bytes, push};
use crate::v2::read::Credit;
use crate::v2::{MalformedReason, ReadFailure, StageTag, WireError};
use crate::{FastMap, FastSet};
use std::num::NonZeroU64;
use std::{borrow::Cow, collections::TryReserveError};

/// The cryptographic debit of one unwrap of a recipient entry: the base of
/// `32` and one unit for each eight bytes of the `48` wrapped bytes.
const UNWRAP_UNITS: u128 = 32 + 48 / 8;

/// A clear key-table or resolution diagnostic. Its fields carry no plaintext.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyFinding {
    /// Item position within the segment at which P8 reports the finding.
    pub position: u64,
    /// Item-level or recipient-entry reason.
    pub reason: KeyFindingReason,
}
/// P8 public key processing decisions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum KeyFindingReason {
    /// This recipient entry did not satisfy its individual rules.
    Recipient {
        /// Index in this frame's recipient list.
        index: u64,
        /// First broken rule.
        reason: MalformedReason,
    },
    /// An admitted held recipient entry failed to open.
    UnwrapFailed {
        /// Recipient index in declaration order.
        index: u64,
    },
    /// Candidate segment keys differed.
    KeyConflict,
    /// No candidate. The count includes every seal under the entry.
    SegmentKeyNotHeld {
        /// Sealed frames under the key in this segment.
        count: u64,
    },
}

/// Host failure when admitting a key table, or the first wire-grammar violation.
#[derive(Debug)]
pub(in crate::v2) enum TableError {
    /// Malformed deterministic record.
    Wire(WireError),
    /// The host refused storage.
    Allocation(TryReserveError),
}
thin_rust_error::variant_from!(TableError { Wire(WireError), Allocation(TryReserveError) });

#[derive(Clone)]
struct Wrap {
    recipient: [u8; 32],
    entry: u64,
    packet: WrappedKey,
}
/// A checked key declaration awaits the next nontransparent item of its segment.
pub(in crate::v2) struct PendingKey<'a> {
    position: u64,
    cipher: u64,
    id: [u8; 32],
    context: Cow<'a, [u8]>,
    wraps: Cow<'a, [Wrap]>,
    findings: Cow<'a, [KeyFinding]>,
}

impl PendingKey<'_> {
    pub(in crate::v2) fn matches_direct(&self, id: &[u8; 32], context: &[u8]) -> bool {
        self.cipher == 1
            && self.id == *id
            && self.context.as_ref() == context
            && self.wraps.is_empty()
    }

    pub(in crate::v2) fn snapshot(&self) -> PendingKey<'_> {
        PendingKey {
            position: self.position,
            cipher: self.cipher,
            id: self.id,
            context: Cow::Borrowed(&self.context),
            wraps: Cow::Borrowed(&self.wraps),
            findings: Cow::Borrowed(&self.findings),
        }
    }
}
purrdf_hash::debug_non_exhaustive!(PendingKey<'_> {position});

struct Entry<'a> {
    first_position: u64,
    cipher: u64,
    id: [u8; 32],
    context: Cow<'a, [u8]>,
    wraps: Cow<'a, [Wrap]>,
    resolved: bool,
    key: Option<Cow<'a, SegmentKey>>,
    uses: u64,
    absent: Option<usize>,
}

/// Sealing table of one P1 segment. Submit only P1-admitted key frames.
/// Start a new table at every opener, including a resync.
#[derive(Default)]
pub(in crate::v2) struct KeyTable<'a> {
    incremental: bool,
    missing_update: Option<KeyFinding>,
    keys: Vec<Entry<'a>>,
    ids: FastMap<[u8; 32], usize>,
    prior_uses: FastSet<u64>,
    findings: Vec<KeyFinding>,
}
purrdf_hash::debug_non_exhaustive!(KeyTable<'_> {});
impl<'a> KeyTable<'a> {
    /// Forward mode delivers and releases each finding. A later seal replaces the earlier missing-key count.
    pub(in crate::v2) fn incremental() -> Self {
        Self {
            incremental: true,
            ..Self::default()
        }
    }
    /// Apply the prepared entry only at the first seal under its assigned index.
    pub(in crate::v2) fn settle(
        &mut self,
        pending: PendingKey<'a>,
        next: Option<(u64, u64)>,
    ) -> Result<bool, TryReserveError> {
        let index = self.keys.len();
        let Some((_, first_position)) = next.filter(|(n, _)| *n == index as u64) else {
            return Ok(false);
        };
        self.keys.try_reserve(1)?;
        self.ids.try_reserve(1)?;
        self.findings.try_reserve(pending.findings.len())?;
        self.findings.extend_from_slice(&pending.findings);
        self.ids.insert(pending.id, index);
        self.keys.push(Entry {
            first_position,
            cipher: pending.cipher,
            id: pending.id,
            context: pending.context,
            wraps: pending.wraps,
            resolved: false,
            key: None,
            uses: 0,
            absent: None,
        });
        Ok(true)
    }

    /// An end projection borrows the wrapped and resolved keys of the live stream.
    pub(in crate::v2) fn snapshot(&self) -> Result<KeyTable<'_>, TryReserveError> {
        let mut table = KeyTable {
            incremental: self.incremental,
            missing_update: self.missing_update,
            ..KeyTable::default()
        };
        table.keys.try_reserve_exact(self.keys.len())?;
        table.keys.extend(self.keys.iter().map(|e| Entry {
            first_position: e.first_position,
            cipher: e.cipher,
            id: e.id,
            context: Cow::Borrowed(&e.context),
            wraps: Cow::Borrowed(&e.wraps),
            resolved: e.resolved,
            key: e.key.as_deref().map(Cow::Borrowed),
            uses: e.uses,
            absent: e.absent,
        }));
        table.ids.try_reserve(self.ids.len())?;
        table.ids.extend(self.ids.iter().map(|(k, v)| (*k, *v)));
        table.prior_uses.try_reserve(self.prior_uses.len())?;
        table.prior_uses.extend(self.prior_uses.iter().copied());
        table.findings.try_reserve_exact(self.findings.len())?;
        table.findings.extend_from_slice(&self.findings);
        Ok(table)
    }

    /// Clear diagnostics in decision order, with missing-key counts updated as frames arrive.
    pub(in crate::v2) fn take_findings(&mut self) -> Vec<KeyFinding> {
        std::mem::take(&mut self.findings)
    }

    pub(in crate::v2) const fn missing_update(&mut self) -> Option<KeyFinding> {
        self.missing_update.take()
    }

    /// Note the envelope's key index independently of whether its link, payload or position passed.
    /// # Errors
    /// Propagates host storage refusal.
    pub(in crate::v2) fn observe_seal(&mut self, index: u64) -> Result<(), TryReserveError> {
        if let Some(entry) = usize::try_from(index)
            .ok()
            .and_then(|i| self.keys.get_mut(i))
        {
            entry.uses += 1;
            if let Some(i) = entry.absent {
                let reason = KeyFindingReason::SegmentKeyNotHeld { count: entry.uses };
                if self.incremental {
                    self.missing_update = Some(KeyFinding {
                        position: entry.first_position,
                        reason,
                    });
                } else {
                    self.findings[i].reason = reason;
                }
            }
        } else {
            self.prior_uses.try_reserve(1)?;
            self.prior_uses.insert(index);
        }
        Ok(())
    }

    /// Check the frame and retain only recipient entries this reader might open.
    pub(in crate::v2) fn prepare(
        &self,
        position: u64,
        registry: NonZeroU64,
        content: &[u8],
        plain_storage: bool,
        payload: &[u8],
        inputs: &SealingInputs,
    ) -> Result<PendingKey<'static>, TableError> {
        let refuse = |reason| TableError::Wire(WireError::new(reason, 0));
        let mut fields = Fields::new(content);
        fields.record(2)?;
        let declared_keys = fields.uint()?;
        let declared_wraps = fields.uint()?;
        fields.finish()?;
        if !plain_storage {
            return Err(refuse(MalformedReason::ForbiddenCombination));
        }
        if declared_keys == 0 && declared_wraps == 0 {
            return Err(refuse(MalformedReason::OutOfRange));
        }
        let mut f = Fields::new(payload);
        f.record(2)?;
        let key_count = f.array()?;
        let mut key = None;
        let mut wide_context = false;
        let mut repeated = false;
        for _ in 0..key_count {
            f.record(3)?;
            let id = *f.fixed_bytes()?;
            let cipher = f.registry_value(registry, 1)?.get();
            let context = f.bytes()?;
            wide_context |= context.len() > 64;
            repeated |= self.ids.contains_key(&id);
            key = Some((id, cipher, context));
        }
        let wraps_count = f.array()?;
        let wraps_bytes = f.remaining();
        for _ in 0..wraps_count {
            parse_wrap(&mut f, registry)?;
        }
        f.finish()?;
        if key_count != declared_keys || wraps_count != declared_wraps {
            return Err(refuse(MalformedReason::InconsistentCounts));
        }
        if wide_context {
            return Err(refuse(MalformedReason::WrongLength));
        }
        if repeated {
            return Err(refuse(MalformedReason::UnorderedOrRepeated));
        }
        let index = self.keys.len() as u64;
        let Some((id, cipher, context)) = key.filter(|_| key_count == 1) else {
            return Err(refuse(MalformedReason::UnorderedOrRepeated));
        };
        if self.prior_uses.contains(&index) {
            return Err(refuse(MalformedReason::UnorderedOrRepeated));
        }
        let mut wraps = Vec::new();
        let mut f = Fields::new(wraps_bytes);
        let mut previous = None;
        let mut findings = Vec::new();
        for i in 0..wraps_count {
            let wrap = parse_wrap(&mut f, registry)?;
            let pair = (wrap.recipient, wrap.target);
            if wrap.suite == 1 {
                let reason = if wrap.enc.len() != 1120 || wrap.wrapped.len() != 48 {
                    Some(MalformedReason::WrongLength)
                } else if wrap.target != id && !self.ids.contains_key(&wrap.target) {
                    Some(MalformedReason::OutOfRange)
                } else if wrap.target != id || previous.is_some_and(|old| old >= pair) {
                    Some(MalformedReason::UnorderedOrRepeated)
                } else {
                    None
                };
                if let Some(reason) = reason {
                    push(
                        &mut findings,
                        KeyFinding {
                            position,
                            reason: KeyFindingReason::Recipient { index: i, reason },
                        },
                    )?;
                } else if inputs.recipients.contains_key(&wrap.recipient) && cipher == 1 {
                    push(
                        &mut wraps,
                        Wrap {
                            recipient: wrap.recipient,
                            entry: i,
                            packet: WrappedKey {
                                encapsulation: wrap.enc.as_chunks::<1120>().0[0],
                                wrapped: wrap.wrapped.as_chunks::<48>().0[0],
                            },
                        },
                    )?;
                }
            }
            previous = Some(pair);
        }
        Ok(PendingKey {
            position,
            cipher,
            id,
            context: Cow::Owned(copy_bytes(context)?),
            wraps: Cow::Owned(wraps),
            findings: Cow::Owned(findings),
        })
    }

    /// Resolve all admitted held wraps in declaration order at first use.
    /// A missing result leaves the private content unavailable.
    /// Each unwrap is debited from `credit`, when one is given, before it
    /// runs: `32 + ceil(48 / 8)` for each admitted recipient entry whose
    /// recipient key the caller holds, in the order of the entries. A key
    /// held directly debits nothing.
    /// # Errors
    /// Propagates a host storage refusal, or the stop of a failed debit or an
    /// observed signal.
    pub(super) fn resolve(
        &mut self,
        opener: &[u8; 32],
        index: u64,
        inputs: &SealingInputs,
        mut credit: Option<&mut Credit<'_>>,
    ) -> Result<Option<ResolvedKey<'_>>, ReadFailure> {
        let Some(entry) = usize::try_from(index)
            .ok()
            .and_then(|i| self.keys.get_mut(i))
        else {
            return Ok(None);
        };
        if !entry.resolved {
            let position = entry.first_position;
            self.findings.try_reserve(entry.wraps.len() + 1)?;
            if entry.cipher == 1 {
                entry.key = inputs.direct.get(&entry.id).cloned().map(Cow::Owned);
            }
            let mut conflict = false;
            for wrap in entry.wraps.iter() {
                let Some(key) = inputs.recipients.get(&wrap.recipient) else {
                    continue;
                };
                let unwrapped = match credit.as_deref_mut() {
                    Some(credit) => {
                        credit.debit_operation(
                            (StageTag::SealedKeyResolution, opener, &entry.id, wrap.entry),
                            UNWRAP_UNITS,
                        )?;
                        if let Some(kept) = credit.unwrapped(opener, &entry.id, wrap.entry) {
                            kept.clone().ok_or(WrapError)
                        } else {
                            let result = key
                                .unwrap_bounded(
                                    opener,
                                    &entry.id,
                                    &wrap.packet,
                                    credit.verification,
                                )
                                .map_err(ReadFailure::Stopped)?;
                            credit.keep_unwrapped(
                                (opener, &entry.id, wrap.entry),
                                result.as_ref().ok().cloned(),
                            )?;
                            result
                        }
                    }
                    None => key.unwrap_key(opener, &entry.id, &wrap.packet),
                };
                match unwrapped {
                    Ok(candidate) => {
                        if let Some(existing) = &entry.key {
                            conflict |= existing.raw != candidate.raw;
                        } else {
                            entry.key = Some(Cow::Owned(candidate));
                        }
                    }
                    Err(_) => self.findings.push(KeyFinding {
                        position,
                        reason: KeyFindingReason::UnwrapFailed { index: wrap.entry },
                    }),
                }
            }
            let reason = if conflict {
                entry.key = None;
                Some(KeyFindingReason::KeyConflict)
            } else if entry.key.is_none() {
                entry.absent = Some(self.findings.len());
                Some(KeyFindingReason::SegmentKeyNotHeld { count: entry.uses })
            } else {
                None
            };
            if let Some(reason) = reason {
                self.findings.push(KeyFinding { position, reason });
            }
            entry.wraps = Cow::Borrowed(&[]);
            entry.resolved = true;
        }
        Ok(entry
            .key
            .as_deref()
            .map(|key| (&entry.id, entry.context.as_ref(), key)))
    }
    /// Only an admitted entry with a held candidate can ever expose a private index.
    pub(in crate::v2) fn can_open(&self, index: u64, inputs: &SealingInputs) -> bool {
        usize::try_from(index)
            .ok()
            .and_then(|i| self.keys.get(i))
            .is_some_and(|entry| {
                if entry.resolved {
                    entry.key.is_some()
                } else {
                    entry.cipher == 1
                        && (inputs.direct.contains_key(&entry.id) || !entry.wraps.is_empty())
                }
            })
    }

    pub(in crate::v2) fn opened_id(&self, index: u64) -> Option<[u8; 32]> {
        let entry = self.keys.get(usize::try_from(index).ok()?)?;
        entry.key.as_ref().map(|_| entry.id)
    }

    /// Number of admitted entries, used for the clear index check even for keyless reads.
    #[must_use]
    pub(in crate::v2) fn len(&self) -> usize {
        self.keys.len()
    }
}

type ResolvedKey<'a> = (&'a [u8; 32], &'a [u8], &'a SegmentKey);

struct WireWrap<'a> {
    suite: u64,
    recipient: [u8; 32],
    target: [u8; 32],
    enc: &'a [u8],
    wrapped: &'a [u8],
}
fn parse_wrap<'a>(f: &mut Fields<'a>, registry: NonZeroU64) -> Result<WireWrap<'a>, WireError> {
    f.record(5)?;
    Ok(WireWrap {
        suite: f.registry_value(registry, 1)?.get(),
        recipient: *f.fixed_bytes()?,
        target: *f.fixed_bytes()?,
        enc: f.bytes()?,
        wrapped: f.bytes()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_transparent_use_after_a_declaration_does_not_block_its_first_ordinary_seal() {
        let mut table = KeyTable::default();
        let pending = PendingKey {
            position: 1,
            cipher: 1,
            id: [7; 32],
            context: Cow::Borrowed(b"file"),
            wraps: Cow::Borrowed(&[]),
            findings: Cow::Borrowed(&[]),
        };
        table.observe_seal(0).unwrap();
        assert!(table.settle(pending, Some((0, 3))).unwrap());
    }
}
