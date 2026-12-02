// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Bounded placement state for the sealed member index of each segment key.

use super::{InnerKind, MEMBERS_PER_RUN};
use crate::v2::{MalformedReason, ReadFailure, WireError, fields::Fields, index::read_pack_member};
use std::collections::TryReserveError;

#[derive(Clone, Copy, Debug, Default)]
struct Run {
    boundary: u64,
    counting_start: u64,
    packs: u8,
    members: u32,
    uncounted: bool,
}

impl Run {
    /// A newer unresolved or unattributed frame bounds the suffix with certain counts.
    fn advance_start(&mut self, ordinal: u64) {
        if ordinal > self.counting_start {
            self.counting_start = ordinal;
            self.packs = 0;
            self.members = 0;
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Ordinary {
    Other,
    Unattributed,
    Unopened(usize),
    Pack(usize, Option<u64>),
}

#[derive(Debug, Default)]
pub(in crate::v2) struct MemberLayout {
    keys: Vec<Run>,
    unattributed: u64,
    previous: Option<(u64, Ordinary)>,
    current: Option<(u64, Ordinary)>,
}

impl MemberLayout {
    pub(in crate::v2) fn snapshot(&self) -> Result<Self, TryReserveError> {
        let mut keys = Vec::new();
        keys.try_reserve_exact(self.keys.len())?;
        keys.extend_from_slice(&self.keys);
        Ok(Self {
            keys,
            unattributed: self.unattributed,
            previous: self.previous,
            current: self.current,
        })
    }

    /// The preceding ordinary frame is fully classified by the time the next one arrives.
    pub(in crate::v2) fn envelope(
        &mut self,
        ordinal: Option<u64>,
        sealed: bool,
        index: Option<u64>,
        key_count: usize,
    ) -> Result<(), TryReserveError> {
        if key_count > self.keys.len() {
            self.keys.try_reserve(key_count - self.keys.len())?;
            self.keys.resize(key_count, Run::default());
        }
        if let Some((ordinal, kind)) = self.current {
            match kind {
                Ordinary::Unattributed => self.unattributed = ordinal,
                Ordinary::Unopened(key) => self.keys[key].advance_start(ordinal),
                Ordinary::Pack(key, count) => {
                    let run = &mut self.keys[key];
                    run.advance_start(self.unattributed);
                    if let Some(count) = count {
                        run.packs = (run.packs + 1).min(2);
                        run.members = (u64::from(run.members).saturating_add(count))
                            .min(MEMBERS_PER_RUN as u64 + 1)
                            as u32;
                    } else {
                        run.uncounted = true;
                    }
                }
                Ordinary::Other => {}
            }
        }
        self.previous = self.current;
        let kind = match (sealed, index) {
            (true, None) => Ordinary::Unattributed,
            (true, Some(key)) if key < key_count as u64 => Ordinary::Unopened(key as usize),
            _ => Ordinary::Other,
        };
        // An ordinary frame without an effective identifier has no ordinal and breaks adjacency.
        self.current = ordinal.map(|ordinal| (ordinal, kind));
        Ok(())
    }

    pub(in crate::v2) fn opened(&mut self, kind: Option<InnerKind>) {
        if let Some((_, current)) = &mut self.current
            && let Ordinary::Unopened(key) = *current
        {
            *current = if kind == Some(InnerKind::Pack) {
                Ordinary::Pack(key, None)
            } else {
                Ordinary::Other
            };
        }
    }

    pub(in crate::v2) fn follows_pack(&self, key: u64) -> bool {
        matches!(self.previous, Some((_, Ordinary::Pack(k, _))) if k as u64 == key)
    }

    pub(in crate::v2) fn pack_count(&mut self, count: u64) {
        if let Some((_, Ordinary::Pack(_, units))) = &mut self.current {
            *units = Some(count);
        }
    }

    pub(in crate::v2) fn check(
        &mut self,
        key: u64,
        ordinal: u64,
        mut content: Fields<'_>,
        payload: &[u8],
    ) -> Result<u64, ReadFailure> {
        content.record(2)?;
        let first = content.uint()?;
        let count = content.uint()?;
        let mut fields = Fields::new(payload);
        let actual = fields.array()?;
        let mut ordered = true;
        let mut previous = None;
        for _ in 0..actual {
            let entry = read_pack_member(&mut fields)?;
            ordered &= previous.is_none_or(|old| old < entry);
            previous = Some(entry);
        }
        fields.finish()?;
        let malformed = |reason| ReadFailure::Wire(WireError::new(reason, 0));
        if count != actual {
            return Err(malformed(MalformedReason::InconsistentCounts));
        }
        if first >= ordinal {
            return Err(malformed(MalformedReason::OutOfRange));
        }
        let key = usize::try_from(key).map_err(|_| ReadFailure::MissingContent)?;
        let run = self.keys.get_mut(key).ok_or(ReadFailure::MissingContent)?;
        run.advance_start(self.unattributed);
        let neighbour = self.previous.is_some_and(|(at, kind)| {
            (first == 0 || first != at)
                && match kind {
                    Ordinary::Pack(k, _) | Ordinary::Unopened(k) => k == key,
                    Ordinary::Unattributed => true,
                    Ordinary::Other => false,
                }
        });
        let placed = (run.boundary..=run.counting_start).contains(&first);
        if !ordered
            || !neighbour
            || !placed
            || (run.packs == 2 && run.members as usize > MEMBERS_PER_RUN)
            || (run.counting_start == run.boundary && !run.uncounted && run.packs == 0)
        {
            return Err(malformed(MalformedReason::UnorderedOrRepeated));
        }
        *run = Run {
            boundary: ordinal,
            counting_start: ordinal,
            ..Run::default()
        };
        Ok(first)
    }
}
