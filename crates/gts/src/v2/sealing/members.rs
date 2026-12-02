// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use super::{InnerKind, MemberLayout};
use crate::FastMap;
use crate::v2::{
    ReadFailure,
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
    valid_index: bool,
    follows_pack: bool,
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
pub(in crate::v2) struct MemberHistory {
    pub(in crate::v2) layout: MemberLayout,
    events: FastMap<u64, Vec<Observed>>,
}
purrdf_hash::debug_non_exhaustive!(MemberHistory {});
impl MemberHistory {
    pub(in crate::v2) fn envelope(
        &mut self,
        key: u64,
        ordinal: u64,
        offset: usize,
    ) -> Result<(), TryReserveError> {
        self.events.try_reserve(1)?;
        push(
            self.events.entry(key).or_default(),
            Observed {
                ordinal,
                offset,
                kind: None,
                members: Vec::new(),
                valid_index: false,
                follows_pack: false,
                discrepancies: 0,
            },
        )
    }
    pub(in crate::v2) fn opened(&mut self, key: u64, kind: Option<InnerKind>) {
        self.layout.opened(kind);
        let Some(events) = self.events.get_mut(&key) else {
            return;
        };
        if matches!(kind, Some(InnerKind::Pack | InnerKind::Members)) {
            if let Some(last) = events.last_mut() {
                last.kind = kind;
                last.follows_pack =
                    kind == Some(InnerKind::Members) && self.layout.follows_pack(key);
            }
        } else {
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
        if let Some(pack) = self
            .events
            .get_mut(&key)
            .and_then(|events| events.last_mut())
        {
            push(&mut pack.members, (digest, ordinal, index as u64))?;
        }
        Ok(())
    }
    pub(in crate::v2) fn check(
        &mut self,
        key: u64,
        ordinal: u64,
        content: Fields<'_>,
        payload: &[u8],
    ) -> Result<(), ReadFailure> {
        let first = self.layout.check(key, ordinal, content, payload)?;
        let (current, earlier) = self
            .events
            .get_mut(&key)
            .and_then(|events| events.split_last_mut())
            .ok_or(ReadFailure::MissingContent)?;
        let start = earlier.partition_point(|event| event.ordinal < first);
        let coverage = &earlier[start..];
        let mut expected = Vec::new();
        for event in coverage {
            expected.try_reserve(event.members.len())?;
            expected.extend_from_slice(&event.members);
        }
        expected.sort_unstable();
        let mut expected = expected.into_iter().peekable();
        let mut fields = Fields::new(payload);
        let count = fields.array()?;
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
        for events in self.events.values() {
            if events.iter().any(|e| e.kind.is_none()) {
                continue;
            }
            let mut run: Option<(usize, usize)> = None;
            let report = |end: usize, target: &mut Vec<MemberFinding>| {
                let last = &events[end];
                if !events.get(end + 1).is_some_and(|e| e.follows_pack) {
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
