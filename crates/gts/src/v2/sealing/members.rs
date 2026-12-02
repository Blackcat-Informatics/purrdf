// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use super::InnerKind;
use crate::FastMap;
use crate::v2::{
    MalformedReason, ReadFailure, WireError,
    fields::{Fields, push},
    index::read_pack_member,
};
use std::collections::TryReserveError;

type Member = ([u8; 32], u64, u64);
pub(in crate::v2) const MEMBERS_PER_RUN: usize = 1 << 20;

struct Observed {
    ordinal: u64,
    offset: usize,
    kind: Option<InnerKind>,
    members: Vec<Member>,
    unit_count: u64,
    valid_index: bool,
    discrepancies: u64,
}

/// A key holder compared a private member-index claim against admitted packs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemberFinding {
    /// Offset of the private index, or of a pack missing its required index.
    pub offset: usize,
    /// Number of missing or false claims at this frame.
    pub count: u64,
}

#[derive(Default)]
pub(in crate::v2) struct MemberHistory(FastMap<u64, Vec<Observed>>);
purrdf_hash::debug_non_exhaustive!(MemberHistory {});
impl MemberHistory {
    pub(in crate::v2) fn snapshot_layout(&self) -> Result<Self, TryReserveError> {
        let mut state = Self::default();
        state.0.try_reserve(self.0.len())?;
        for (&key, events) in &self.0 {
            let mut history = Vec::new();
            history.try_reserve_exact(events.len())?;
            history.extend(events.iter().map(|event| Observed {
                ordinal: event.ordinal,
                offset: event.offset,
                kind: event.kind,
                unit_count: event.unit_count,
                members: Vec::new(),
                valid_index: event.valid_index,
                discrepancies: 0,
            }));
            state.0.insert(key, history);
        }
        Ok(state)
    }

    pub(in crate::v2) fn pack_count(&mut self, key: u64, count: u64) {
        if let Some(event) = self.0.get_mut(&key).and_then(|e| e.last_mut()) {
            event.unit_count = count;
        }
    }

    pub(in crate::v2) fn envelope(
        &mut self,
        key: u64,
        ordinal: u64,
        offset: usize,
    ) -> Result<(), TryReserveError> {
        self.0.try_reserve(1)?;
        push(
            self.0.entry(key).or_default(),
            Observed {
                ordinal,
                offset,
                kind: None,
                members: Vec::new(),
                unit_count: 0,
                valid_index: false,
                discrepancies: 0,
            },
        )
    }
    pub(in crate::v2) fn opened(&mut self, key: u64, kind: InnerKind) {
        let Some(events) = self.0.get_mut(&key) else {
            return;
        };
        if matches!(kind, InnerKind::Pack | InnerKind::Members) {
            if let Some(last) = events.last_mut() {
                last.kind = Some(kind);
            }
        } else {
            // Ordinal gaps preserve the neighbour check. Other opened types carry
            // neither a member count nor an index claim for this key.
            events.pop();
        }
    }
    pub(in crate::v2) fn unit(
        &mut self,
        key: u64,
        digest: [u8; 32],
        ordinal: u64,
        index: usize,
    ) -> Result<(), TryReserveError> {
        if let Some(pack) = self.0.get_mut(&key).and_then(|events| events.last_mut()) {
            push(&mut pack.members, (digest, ordinal, index as u64))?;
            pack.unit_count += 1;
        }
        Ok(())
    }
    pub(in crate::v2) fn check(
        &mut self,
        key: u64,
        ordinal: u64,
        mut content: Fields<'_>,
        payload: &[u8],
        compare_claims: bool,
    ) -> Result<(), ReadFailure> {
        content.record(2)?;
        let first = content.uint()?;
        let count = content.uint()?;
        let mut fields = Fields::new(payload);
        let actual = fields.array()?;
        let mut ordered = true;
        let mut previous = None;
        for _ in 0..actual {
            let entry = read_pack_member(&mut fields)?;
            ordered &= previous.is_none_or(|previous| previous < entry);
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
        if !ordered {
            return Err(malformed(MalformedReason::UnorderedOrRepeated));
        }
        let (current, earlier) = self
            .0
            .get_mut(&key)
            .and_then(|events| events.split_last_mut())
            .ok_or(ReadFailure::MissingContent)?;
        let start = earlier.partition_point(|event| event.ordinal < first);
        let coverage = &earlier[start..];
        let mut expected = Vec::new();
        let mut packs = 0;
        let mut complete = true;
        let mut unit_count = 0u64;
        for event in coverage {
            if event.kind == Some(InnerKind::Pack) || event.kind.is_none() {
                complete &= event.kind.is_some();
                packs += 1;
                unit_count = unit_count.saturating_add(event.unit_count);
                if compare_claims {
                    expected.try_reserve(event.members.len())?;
                    expected.extend_from_slice(&event.members);
                }
            }
        }
        if !coverage.last().is_some_and(|event| {
            event.ordinal + 1 == ordinal
                && (event.kind == Some(InnerKind::Pack) || event.kind.is_none())
        }) || (complete && packs > 1 && unit_count > MEMBERS_PER_RUN as u64)
        {
            return Err(malformed(MalformedReason::UnorderedOrRepeated));
        }
        if !compare_claims {
            current.valid_index = true;
            return Ok(());
        }
        expected.sort_unstable();
        let mut expected = expected.into_iter().peekable();
        let mut fields = Fields::new(payload);
        fields.array()?;
        let mut misses = u64::from(
            first != 0
                && !coverage
                    .first()
                    .is_some_and(|e| e.ordinal == first && e.valid_index),
        );
        for _ in 0..count {
            let claimed = read_pack_member(&mut fields)?;
            while expected.next_if(|entry| *entry < claimed).is_some() {
                misses += 1;
            }
            misses += u64::from(expected.next_if_eq(&claimed).is_none());
        }
        current.discrepancies = misses + expected.count() as u64;
        current.valid_index = true;
        Ok(())
    }
    pub(in crate::v2) fn finish(
        self,
        findings: &mut Vec<MemberFinding>,
    ) -> Result<(), TryReserveError> {
        for events in self.0.values() {
            if events.iter().any(|e| e.kind.is_none()) {
                continue;
            }
            let mut run: Option<(usize, usize)> = None;
            let report = |end: usize, target: &mut Vec<MemberFinding>| {
                let last = &events[end];
                if !events.get(end + 1).is_some_and(|e| {
                    e.ordinal == last.ordinal + 1 && e.kind == Some(InnerKind::Members)
                }) {
                    push(
                        target,
                        MemberFinding {
                            offset: last.offset,
                            count: 1,
                        },
                    )?;
                }
                Ok::<_, TryReserveError>(())
            };
            for (i, event) in events.iter().enumerate() {
                if event.discrepancies > 0 {
                    push(
                        findings,
                        MemberFinding {
                            offset: event.offset,
                            count: event.discrepancies,
                        },
                    )?;
                }
                if event.kind == Some(InnerKind::Pack) {
                    let mut count = event.members.len();
                    if let Some((end, old)) = run {
                        if old.saturating_add(count) > MEMBERS_PER_RUN {
                            report(end, findings)?;
                        } else {
                            count += old;
                        }
                    }
                    run = Some((i, count));
                }
            }
            if let Some((end, _)) = run {
                report(end, findings)?;
            }
        }
        findings.sort_unstable_by_key(|f| f.offset);
        Ok(())
    }
}
