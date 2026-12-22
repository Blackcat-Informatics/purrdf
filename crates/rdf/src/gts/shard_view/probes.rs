// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Complete, operation-local scans in global SPOG order.

use core::num::NonZeroU64;
use core::ops::Range;

use purrdf_core::{FastMap, QuadIds, SubjectOrderedScan, hash::reserve_map_with_memory};
use purrdf_gts::v2::snapshot::native::NativePattern;
use purrdf_lex::allocation::Shared;

use super::{Account, Grant, Id, ShardQueryError, ShardTermId};

/// Physical work for the quad probes in one strict shard query.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct ShardScanEvidence {
    /// Core scans started, including individual value candidate checks.
    pub started: u64,
    /// Real rows returned by core scans, including rows of incomplete scans.
    pub rows: u64,
    /// Exact probes served from a previously completed probe in this operation.
    pub reused: u64,
    /// Asserted subject cursors opened for ordered joins, including replays.
    pub ordered: u64,
}

impl purrdf_hash::error::StructuredError for ShardScanEvidence {
    purrdf_hash::error_visit! {
        @record self { started, rows, reused, ordered } => "gts-shard-query-scans" {
            "started" => Unsigned(u128::from(self.started)),
            "rows" => Unsigned(u128::from(self.rows)),
            "reused" => Unsigned(u128::from(self.reused)),
            "ordered" => Unsigned(u128::from(self.ordered)),
        }
    }
}

type Batch = Shared<(Vec<[u64; 4]>, Grant)>;

pub(super) struct Probes {
    complete: FastMap<NativePattern, Batch>,
    remaining: usize,
    grant: Grant,
    pub(super) evidence: ShardScanEvidence,
}

impl Probes {
    pub(super) fn new(account: &Account, remaining: usize) -> Self {
        Self {
            complete: FastMap::default(),
            remaining,
            grant: account.grant(),
            evidence: ShardScanEvidence::default(),
        }
    }

    pub(super) fn get(&mut self, pattern: NativePattern) -> Option<Rows> {
        let rows = self.complete.get(&pattern)?;
        self.evidence.reused = self.evidence.reused.saturating_add(1);
        Some(Rows::Retained(rows.clone()))
    }

    pub(super) fn retain(
        &mut self,
        pattern: NativePattern,
        rows: Vec<[u64; 4]>,
        mut grant: Grant,
    ) -> Result<Rows, ShardQueryError> {
        // Bound negative probes too. Exhausting retention leaves an ordinary
        // owning cursor. Every allocation still requires workspace admission.
        let Some(remaining) = self.remaining.checked_sub(rows.len().max(1)) else {
            return Ok(Rows::Owned(rows, grant));
        };
        let size = self
            .complete
            .len()
            .checked_add(1)
            .ok_or(ShardQueryError::Capacity)?;
        reserve_map_with_memory(&mut self.complete, size, &mut self.grant.memory())?;
        grant
            .memory()
            .add_bytes(Batch::allocation_layout().size())?;
        let batch = Shared::try_new((rows, grant)).map_err(|_| ShardQueryError::Allocation)?;
        self.complete.insert(pattern, batch.clone());
        self.remaining = remaining;
        Ok(Rows::Retained(batch))
    }
}

pub(super) enum Rows {
    Owned(Vec<[u64; 4]>, Grant),
    Retained(Batch),
}

impl Rows {
    fn parts(&self) -> (&[[u64; 4]], &Grant) {
        match self {
            Self::Owned(rows, grant) => (rows, grant),
            Self::Retained(batch) => (&batch.0, &batch.1),
        }
    }
}

fn term(rank: u64) -> ShardTermId {
    ShardTermId(Id::Wire(
        NonZeroU64::new(rank).expect("verified P10 term rank"),
    ))
}

pub(super) struct SubjectCursor {
    rows: Option<Rows>,
    unread: Range<usize>,
}

impl SubjectCursor {
    pub(super) fn new(
        rows: Option<Rows>,
        first: Option<ShardTermId>,
        last: Option<ShardTermId>,
    ) -> Self {
        let all = rows.as_ref().map_or(&[][..], |batch| batch.parts().0);
        let end = last.map_or(all.len(), |id| all.partition_point(|q| term(q[0]) <= id));
        let mut cursor = Self {
            rows,
            unread: 0..end,
        };
        if let Some(minimum) = first {
            cursor.advance_to(minimum);
        }
        cursor
    }
}

impl Iterator for SubjectCursor {
    type Item = QuadIds<ShardTermId>;

    fn next(&mut self) -> Option<Self::Item> {
        let (rows, grant) = self.rows.as_ref()?.parts();
        // Another cursor or a workspace reservation can fail after this
        // scan completes. Every live arm shares the same sticky failure.
        if grant.account.usage().failure.is_some() {
            return None;
        }
        let [s, p, o, g] = rows[self.unread.next()?];
        Some(QuadIds {
            s: term(s),
            p: term(p),
            o: term(o),
            g: NonZeroU64::new(g).map(|n| ShardTermId(Id::Wire(n))),
        })
    }
}

impl SubjectOrderedScan<ShardTermId> for SubjectCursor {
    fn advance_to(&mut self, minimum: ShardTermId) {
        if let Some(rows) = &self.rows {
            let rest = &rows.parts().0[self.unread.clone()];
            self.unread.start += rest.partition_point(|q| term(q[0]) < minimum);
        }
    }
}
