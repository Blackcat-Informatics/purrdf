// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Complete, operation-local scans in global SPOG order.

use core::num::NonZeroU64;
use core::ops::Range;

use purrdf_core::{FastMap, QuadIds, SubjectOrderedScan, hash::reserve_map_with_memory};
use purrdf_gts::v2::snapshot::native::NativePattern;
use purrdf_lex::allocation::{Admission, Memory, Shared, StorageError};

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

// The account owns the cache. A cached batch therefore carries the charge
// without holding a reference back to the account.
type Batch = Shared<(Vec<[u64; 4]>, u64)>;

#[derive(Debug, Default)]
pub(super) struct Cache {
    complete: FastMap<NativePattern, Batch>,
    slots: usize,
    table: usize,
}

impl Cache {
    /// Release the whole table under the usage lock. Live cursors keep their
    /// rows and transfer the charge back when the last one closes.
    pub(super) fn evict(&mut self) -> u64 {
        let old = core::mem::take(self);
        let mut refund = old.table as u64;
        for batch in old.complete.into_values() {
            if batch.strong_count() == 1 {
                refund += batch.1;
            }
        }
        refund
    }
}

// A refusal here changes only retention. The caller holds the usage lock
// until it has recorded both the peak during growth and the retained bytes.
struct Headroom {
    limit: usize,
    peak: usize,
}

impl Admission for Headroom {
    fn resize(&mut self, bytes: usize) -> Result<(), StorageError> {
        if bytes > self.limit {
            return Err(StorageError::AdmissionFailed);
        }
        self.peak = self.peak.max(bytes);
        Ok(())
    }
}

pub(super) struct Probes {
    account: Account,
    limit: usize,
    pub(super) evidence: ShardScanEvidence,
}

impl Probes {
    pub(super) fn new(account: &Account, limit: usize) -> Self {
        Self {
            account: account.clone(),
            limit,
            evidence: ShardScanEvidence::default(),
        }
    }

    pub(super) fn get(&mut self, pattern: NativePattern) -> Option<Rows> {
        let batch = self.account.usage().cache.complete.get(&pattern)?.clone();
        self.evidence.reused = self.evidence.reused.saturating_add(1);
        Some(Rows::Retained(
            0..batch.0.len(),
            Some(batch),
            self.account.grant(),
        ))
    }

    /// Share the driver's live batch on a self-join. Copy just the
    /// matching run from an idle batch so it stays evictable.
    pub(super) fn point(
        &mut self,
        mut pattern: NativePattern,
    ) -> Result<Option<Rows>, ShardQueryError> {
        let Some(subject) = pattern.slots[0].take() else {
            return Ok(None);
        };
        let range = {
            let book = self.account.usage();
            let Some(batch) = book.cache.complete.get(&pattern) else {
                return Ok(None);
            };
            let first = batch.0.partition_point(|q| q[0] < subject.get());
            let count = batch.0[first..].partition_point(|q| q[0] == subject.get());
            let run = first..first + count;
            if batch.strong_count() > 1 {
                self.evidence.reused = self.evidence.reused.saturating_add(1);
                return Ok(Some(Rows::Retained(
                    run,
                    Some(batch.clone()),
                    self.account.grant(),
                )));
            }
            if size_of_val(&batch.0[run.clone()]) as u64 > book.limit - book.live {
                return Ok(None);
            }
            run
        };
        let mut rows = Vec::new();
        let mut grant = self.account.grant();
        grant.memory().reserve(&mut rows, range.len())?;
        // The operation lock excludes insertions. A reservation can evict
        // the source, in which case the ordinary point lookup takes over.
        let book = self.account.usage();
        let Some(batch) = book.cache.complete.get(&pattern) else {
            return Ok(None);
        };
        rows.extend_from_slice(&batch.0[range]);
        self.evidence.reused = self.evidence.reused.saturating_add(1);
        Ok(Some(Rows::Owned(rows, grant)))
    }

    pub(super) fn retain(
        &self,
        pattern: NativePattern,
        rows: Vec<[u64; 4]>,
        mut grant: Grant,
    ) -> Result<Rows, ShardQueryError> {
        let mut book = self.account.usage();
        let cost = rows.len().max(1);
        if cost > self.limit - book.cache.slots {
            return Ok(Rows::Owned(rows, grant));
        }
        let old = book.cache.table;
        let shared = Batch::allocation_layout().size();
        let mut room = Headroom {
            limit: old
                .saturating_add(usize::try_from(book.limit - book.live).unwrap_or(usize::MAX)),
            peak: old,
        };
        let mut memory = Memory::resume(&mut room, old);
        let size = book.cache.complete.len() + 1;
        let reserved = memory
            .add_bytes(shared)
            .and_then(|()| reserve_map_with_memory(&mut book.cache.complete, size, &mut memory));
        match reserved {
            Err(StorageError::AdmissionFailed) => return Ok(Rows::Owned(rows, grant)),
            Err(error) => return Err(error.into()),
            Ok(()) => {}
        }
        let total = memory.admitted_bytes();
        let base = book.live - old as u64;
        book.peak = book.peak.max(base + room.peak as u64);
        book.cache.table = total - shared;
        book.live = base + book.cache.table as u64;
        let batch = Shared::try_new_with(|| (rows, grant.transfer() as u64 + shared as u64))
            .map_err(|_| ShardQueryError::Allocation)?;
        book.live += shared as u64;
        book.cache.complete.insert(pattern, batch.clone());
        book.cache.slots += cost;
        drop(book);
        Ok(Rows::Retained(0..batch.0.len(), Some(batch), grant))
    }
}

pub(super) enum Rows {
    Owned(Vec<[u64; 4]>, Grant),
    Retained(Range<usize>, Option<Batch>, Grant),
}

impl Rows {
    fn parts(&self) -> (&[[u64; 4]], &Grant) {
        match self {
            Self::Owned(rows, grant) => (rows, grant),
            Self::Retained(range, Some(batch), grant) => (&batch.0[range.clone()], grant),
            Self::Retained(_, None, _) => unreachable!("only drop takes a retained batch"),
        }
    }
}

impl Drop for Rows {
    fn drop(&mut self) {
        if let Self::Retained(_, slot, grant) = self
            && let Some(batch) = slot.take()
        {
            // Serialize the count check and release with eviction and all
            // other cursor closes, including closes on another thread.
            let mut book = grant.account.usage();
            let refund = if batch.strong_count() == 1 {
                batch.1
            } else {
                0
            };
            drop(batch);
            book.live -= refund;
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
    pub(super) fn new(rows: Option<Rows>) -> Self {
        let rows = rows.filter(|batch| !batch.parts().0.is_empty());
        let end = rows.as_ref().map_or(0, |batch| batch.parts().0.len());
        Self {
            rows,
            unread: 0..end,
        }
    }

    fn release_if_empty(&mut self) {
        if self.unread.is_empty() {
            self.rows = None;
        }
    }
}

impl Iterator for SubjectCursor {
    type Item = QuadIds<ShardTermId>;

    fn next(&mut self) -> Option<Self::Item> {
        let (rows, grant) = self.rows.as_ref()?.parts();
        // Another cursor or a workspace reservation can fail after this
        // scan completes. Every live arm shares the same sticky failure.
        if grant.account.usage().failure.is_some() {
            self.rows = None;
            return None;
        }
        let [s, p, o, g] = rows[self.unread.next()?];
        self.release_if_empty();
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
            self.release_if_empty();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Account, Batch, NativePattern, Probes, Rows, ShardQueryError, SubjectCursor};
    use purrdf_core::WorkspaceReservation;

    #[test]
    fn a_cached_subject_keeps_only_its_own_run_live_under_pressure() {
        let account = Account::new(8192).unwrap();
        let available = 8192 - account.usage().live;
        let mut probes = Probes::new(&account, 4);
        let mut pattern = NativePattern::default();
        let mut grant = account.grant();
        let rows = grant
            .memory()
            .collect([[1, 2, 1, 0], [2, 2, 3, 0], [2, 2, 4, 0], [3, 2, 5, 0]])
            .unwrap();
        let driver = probes.retain(pattern, rows, grant).unwrap();
        pattern.slots[0] = core::num::NonZeroU64::new(2);
        let mut required = account.grant();
        // A live driver leaves no room for a second copy of its own run.
        let spare = 8192 - account.usage().live;
        required.resize(spare).unwrap();
        let mut shared = SubjectCursor::new(probes.point(pattern).unwrap());
        assert_eq!(shared.next().unwrap().o, super::term(3));
        assert_eq!(shared.next().unwrap().o, super::term(4));
        assert!(shared.next().is_none());
        drop(driver);
        required.resize(0).unwrap();
        // An idle batch must yield the other subjects to required storage.
        let mut point = SubjectCursor::new(probes.point(pattern).unwrap());
        required
            .resize(available - 2 * size_of::<[u64; 4]>() as u64)
            .unwrap();
        assert_eq!(point.next().unwrap().o, super::term(3));
        assert_eq!(point.next().unwrap().o, super::term(4));
        required.resize(available).unwrap();
        assert!(point.next().is_none());
    }

    #[test]
    fn required_storage_reclaims_cached_rows_without_invalidating_live_cursors() {
        let account = Account::new(8192).unwrap();
        let mut probes = Probes::new(&account, 2);
        let pattern = NativePattern::default();
        let scan = |probes: &Probes| {
            let mut grant = account.grant();
            let mut rows = Vec::new();
            grant.memory().push(&mut rows, [1, 2, 3, 0]).unwrap();
            probes.retain(pattern, rows, grant).unwrap()
        };
        let available = 8192 - account.usage().live;
        let mut required = account.grant();
        let rows = scan(&probes);
        let replay = probes.get(pattern).unwrap();
        let Rows::Retained(_, Some(batch), _) = &rows else {
            panic!("one row fits the cache");
        };
        let pinned = batch.1;
        let buffer = pinned - Batch::allocation_layout().size() as u64;
        required.resize(available - pinned).unwrap();
        assert!(probes.get(pattern).is_none());
        drop(rows);
        let mut replay = SubjectCursor::new(Some(replay));
        assert!(replay.next().is_some());
        required.resize(available).unwrap();
        assert!(replay.next().is_none());
        required.resize(0).unwrap();
        drop(scan(&probes));
        required.resize(available).unwrap();
        // Refuse the table and then the shared handle. Both owning
        // cursors must still deliver the verified row.
        for room in [pinned, buffer] {
            required.resize(available - room).unwrap();
            let mut cursor = SubjectCursor::new(Some(scan(&probes)));
            assert!(cursor.next().is_some());
            required.resize(available).unwrap();
            assert!(cursor.next().is_none());
            assert!(probes.get(pattern).is_none());
            assert!(account.usage().failure.is_none());
        }
        required.resize(available - buffer + 1).unwrap();
        assert!(matches!(
            account.grant().resize(buffer),
            Err(ShardQueryError::Capacity)
        ));
    }
}
