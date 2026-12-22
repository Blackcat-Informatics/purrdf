// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Complete, operation-local scans in global SPOG order.

use core::num::NonZeroU64;
use core::ops::Range;

use purrdf_core::{FastMap, QuadIds, SubjectOrderedScan, hash::reserve_map_with_memory};
use purrdf_gts::v2::snapshot::native::NativePattern;
use purrdf_lex::allocation::{Admission, Memory, StorageError};

use super::account::Usage;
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

// Only idle buffers live in the table. An empty slot reserves space to
// return a checked-out buffer without allocating when its cursor closes.
type Buffer = Vec<[u64; 4]>;

#[derive(Debug, Default)]
pub(super) struct Cache {
    complete: FastMap<NativePattern, Option<(Buffer, usize)>>,
    slots: usize,
    table: usize,
}

impl Cache {
    pub(super) fn evict(&mut self) -> u64 {
        let old = core::mem::take(self);
        old.table as u64
            + old
                .complete
                .into_values()
                .flatten()
                .map(|(_, bytes)| bytes as u64)
                .sum::<u64>()
    }
}

pub(super) struct Batch {
    pattern: NativePattern,
    rows: Buffer,
    grant: Grant,
}

impl Drop for Batch {
    fn drop(&mut self) {
        let account = self.grant.account.clone();
        let mut book = account.usage();
        if let Some(slot @ None) = book.cache.complete.get_mut(&self.pattern) {
            *slot = Some((core::mem::take(&mut self.rows), self.grant.transfer()));
        }
    }
}

// One driver and one dependent probe cover a binary join. Keep both
// handles inline in the view. Additional concurrent probes can leave a
// fully evictable copy instead of pinning another sharing allocation.
#[derive(Default)]
pub(super) struct Active {
    broad: Slot,
    point: Slot,
}

impl Active {
    fn slot(&self, pattern: NativePattern) -> &Slot {
        if pattern.slots[0].is_some() {
            &self.point
        } else {
            &self.broad
        }
    }
}

// Take this lock before the account lock, never in the reverse order.
#[derive(Default)]
pub(super) struct Slot(std::sync::Mutex<Option<(Batch, usize)>>);

impl Slot {
    fn open(&self, batch: Batch) -> Result<Rows<'_>, ShardQueryError> {
        let mut current = purrdf_core::dataset_view::lock_read_state(&self.0);
        if current.is_none() {
            let end = batch.rows.len();
            *current = Some((batch, 1));
            return Ok(Rows::Shared(self, 0..end));
        }
        drop(current);
        let mut book = batch.grant.account.usage();
        let available = book.limit - book.live;
        if let Some(slot @ None) = book.cache.complete.get_mut(&batch.pattern)
            && let Some((copy, bytes)) = copy_rows(&batch.rows, available)?
        {
            *slot = Some((copy, bytes));
            book.record_copy(bytes);
        }
        drop(book);
        Ok(Rows::Exclusive(batch))
    }

    fn share(&self, pattern: NativePattern, subject: Option<NonZeroU64>) -> Option<Rows<'_>> {
        let mut current = purrdf_core::dataset_view::lock_read_state(&self.0);
        let (batch, count) = current.as_mut()?;
        if batch.pattern != pattern {
            return None;
        }
        let range = subject.map_or_else(|| 0..batch.rows.len(), |s| run(&batch.rows, s));
        *count = count.checked_add(1)?;
        drop(current);
        Some(Rows::Shared(self, range))
    }
}

fn copy_rows(
    rows: &[[u64; 4]],
    available: u64,
) -> Result<Option<(Buffer, usize)>, ShardQueryError> {
    let mut room = Headroom {
        limit: usize::try_from(available).unwrap_or(usize::MAX),
        peak: 0,
    };
    let mut memory = Memory::new(&mut room);
    match memory.collect(rows.iter().copied()) {
        Ok(copy) => Ok(Some((copy, memory.admitted_bytes()))),
        Err(StorageError::AdmissionFailed) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

impl Usage {
    fn record_copy(&mut self, bytes: usize) {
        self.live += bytes as u64;
        self.peak = self.peak.max(self.live);
    }
}

fn run(rows: &[[u64; 4]], subject: NonZeroU64) -> Range<usize> {
    let first = rows.partition_point(|q| q[0] < subject.get());
    let count = rows[first..].partition_point(|q| q[0] == subject.get());
    first..first + count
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

    pub(super) fn get<'a>(
        &mut self,
        active: &'a Active,
        pattern: NativePattern,
    ) -> Result<Option<Rows<'a>>, ShardQueryError> {
        let slot = active.slot(pattern);
        let rows = if let Some(rows) = slot.share(pattern, None) {
            rows
        } else {
            let Some((rows, bytes)) = self
                .account
                .usage()
                .cache
                .complete
                .get_mut(&pattern)
                .and_then(Option::take)
            else {
                return Ok(None);
            };
            slot.open(Batch {
                pattern,
                rows,
                grant: self.account.reclaim(bytes),
            })?
        };
        self.evidence.reused = self.evidence.reused.saturating_add(1);
        Ok(Some(rows))
    }

    /// Share the driver's live batch on a self-join. Copy just the
    /// matching run from an idle batch so it stays evictable.
    pub(super) fn point<'a>(
        &mut self,
        active: &'a Active,
        mut pattern: NativePattern,
    ) -> Result<Option<Rows<'a>>, ShardQueryError> {
        let Some(subject) = pattern.slots[0].take() else {
            return Ok(None);
        };
        let rows = if let Some(rows) = active.broad.share(pattern, Some(subject)) {
            rows
        } else {
            let mut book = self.account.usage();
            let Some(Some((rows, _))) = book.cache.complete.get(&pattern) else {
                return Ok(None);
            };
            let Some((copy, bytes)) = copy_rows(&rows[run(rows, subject)], book.limit - book.live)?
            else {
                return Ok(None);
            };
            book.record_copy(bytes);
            drop(book);
            Rows::Owned(copy, self.account.reclaim(bytes))
        };
        self.evidence.reused = self.evidence.reused.saturating_add(1);
        Ok(Some(rows))
    }

    pub(super) fn retain<'a>(
        &self,
        active: &'a Active,
        pattern: NativePattern,
        rows: Buffer,
        grant: Grant,
    ) -> Result<Rows<'a>, ShardQueryError> {
        let mut book = self.account.usage();
        let cost = rows.len().max(1);
        if cost > self.limit - book.cache.slots || book.cache.complete.contains_key(&pattern) {
            return Ok(Rows::Owned(rows, grant));
        }
        let old = book.cache.table;
        let mut room = Headroom {
            limit: old
                .saturating_add(usize::try_from(book.limit - book.live).unwrap_or(usize::MAX)),
            peak: old,
        };
        let mut memory = Memory::resume(&mut room, old);
        let size = book.cache.complete.len() + 1;
        match reserve_map_with_memory(&mut book.cache.complete, size, &mut memory) {
            Err(StorageError::AdmissionFailed) => return Ok(Rows::Owned(rows, grant)),
            Err(error) => return Err(error.into()),
            Ok(()) => {}
        }
        let base = book.live - old as u64;
        book.cache.table = memory.admitted_bytes();
        book.peak = book.peak.max(base + room.peak as u64);
        book.live = base + book.cache.table as u64;
        book.cache.complete.insert(pattern, None);
        book.cache.slots += cost;
        drop(book);
        active.slot(pattern).open(Batch {
            pattern,
            rows,
            grant,
        })
    }
}

pub(super) enum Rows<'a> {
    Owned(Buffer, Grant),
    Exclusive(Batch),
    Shared(&'a Slot, Range<usize>),
}

impl Rows<'_> {
    fn with_rows<T>(&self, read: impl FnOnce(&[[u64; 4]], &Grant) -> T) -> T {
        match self {
            Self::Owned(rows, grant) => read(rows, grant),
            Self::Exclusive(batch) => read(&batch.rows, &batch.grant),
            Self::Shared(driver, range) => {
                let current = purrdf_core::dataset_view::lock_read_state(&driver.0);
                let (batch, _) = current
                    .as_ref()
                    .expect("a shared cursor holds a reader count");
                let result = read(&batch.rows[range.clone()], &batch.grant);
                drop(current);
                result
            }
        }
    }
}

impl Drop for Rows<'_> {
    fn drop(&mut self) {
        if let Self::Shared(driver, _) = self {
            let mut current = purrdf_core::dataset_view::lock_read_state(&driver.0);
            let (_, count) = current
                .as_mut()
                .expect("a shared cursor holds a reader count");
            *count -= 1;
            if *count == 0 {
                *current = None;
            }
        }
    }
}

fn term(rank: u64) -> ShardTermId {
    ShardTermId(Id::Wire(
        NonZeroU64::new(rank).expect("verified P10 term rank"),
    ))
}

pub(super) struct SubjectCursor<'a> {
    rows: Option<Rows<'a>>,
    unread: Range<usize>,
}

impl<'a> SubjectCursor<'a> {
    pub(super) fn new(rows: Option<Rows<'a>>) -> Self {
        let end = rows
            .as_ref()
            .map_or(0, |batch| batch.with_rows(|rows, _| rows.len()));
        let rows = rows.filter(|_| end != 0);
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

impl Iterator for SubjectCursor<'_> {
    type Item = QuadIds<ShardTermId>;

    fn next(&mut self) -> Option<Self::Item> {
        let index = self.unread.next()?;
        // All cursors stop at the first operational failure.
        let row = self
            .rows
            .as_ref()?
            .with_rows(|rows, grant| grant.account.usage().failure.is_none().then(|| rows[index]));
        let Some([s, p, o, g]) = row else {
            self.rows = None;
            return None;
        };
        self.release_if_empty();
        Some(QuadIds {
            s: term(s),
            p: term(p),
            o: term(o),
            g: NonZeroU64::new(g).map(|n| ShardTermId(Id::Wire(n))),
        })
    }
}

impl SubjectOrderedScan<ShardTermId> for SubjectCursor<'_> {
    fn advance_to(&mut self, minimum: ShardTermId) {
        if let Some(rows) = &self.rows {
            self.unread.start += rows.with_rows(|rows, _| {
                rows[self.unread.clone()].partition_point(|q| term(q[0]) < minimum)
            });
            self.release_if_empty();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Account, Active, NativePattern, Probes, ShardQueryError, SubjectCursor};
    use purrdf_core::WorkspaceReservation;

    #[test]
    fn a_cached_subject_keeps_only_its_own_run_live_under_pressure() {
        let account = Account::new(8192).unwrap();
        let available = 8192 - account.usage().live;
        let slot = Active::default();
        let mut probes = Probes::new(&account, 4);
        let mut pattern = NativePattern::default();
        let mut grant = account.grant();
        let rows = grant
            .memory()
            .collect([[1, 2, 1, 0], [2, 2, 3, 0], [2, 2, 4, 0], [3, 2, 5, 0]])
            .unwrap();
        let driver = probes.retain(&slot, pattern, rows, grant).unwrap();
        pattern.slots[0] = core::num::NonZeroU64::new(2);
        let mut required = account.grant();
        // A live driver leaves no room for a second copy of its own run.
        let spare = 8192 - account.usage().live;
        required.resize(spare).unwrap();
        let mut shared = SubjectCursor::new(probes.point(&slot, pattern).unwrap());
        assert_eq!(shared.next().unwrap().o, super::term(3));
        assert_eq!(shared.next().unwrap().o, super::term(4));
        assert!(shared.next().is_none());
        drop(driver);
        required.resize(0).unwrap();
        // An idle batch must yield the other subjects to required storage.
        let mut point = SubjectCursor::new(probes.point(&slot, pattern).unwrap());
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
        let slot = Active::default();
        let mut probes = Probes::new(&account, 2);
        let pattern = NativePattern::default();
        let scan = |probes: &Probes| {
            let mut grant = account.grant();
            let mut rows = Vec::new();
            grant.memory().push(&mut rows, [1, 2, 3, 0]).unwrap();
            let bytes = (rows.capacity() * size_of::<[u64; 4]>()) as u64;
            (probes.retain(&slot, pattern, rows, grant).unwrap(), bytes)
        };
        let available = 8192 - account.usage().live;
        let mut required = account.grant();
        let (rows, buffer) = scan(&probes);
        let replay = probes.get(&slot, pattern).unwrap().unwrap();
        // Even with two unread cursors, a required reservation can
        // reclaim every byte except the original row allocation.
        required.resize(available - buffer).unwrap();
        assert!(account.usage().cache.complete.is_empty());
        drop(rows);
        let mut replay = SubjectCursor::new(Some(replay));
        assert!(replay.next().is_some());
        required.resize(available).unwrap();
        assert!(replay.next().is_none());
        required.resize(0).unwrap();
        drop(scan(&probes));
        required.resize(available).unwrap();
        // Only the row fits. Declining the table leaves the cursor usable.
        required.resize(available - buffer).unwrap();
        let mut cursor = SubjectCursor::new(Some(scan(&probes).0));
        assert!(cursor.next().is_some());
        required.resize(available).unwrap();
        assert!(cursor.next().is_none());
        assert!(probes.get(&slot, pattern).unwrap().is_none());
        assert!(account.usage().failure.is_none());
        required.resize(available - buffer + 1).unwrap();
        assert!(matches!(
            account.grant().resize(buffer),
            Err(ShardQueryError::Capacity)
        ));
    }
}
