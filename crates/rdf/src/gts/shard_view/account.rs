// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use purrdf_core::WorkspaceReservation;
use purrdf_lex::allocation::{Admission, Memory, Shared, StorageError};
use std::sync::{Mutex, MutexGuard};

use super::{
    ShardQueryError, SnapshotError,
    compound::{Refusal, ShardFailure},
    probes::Cache,
};

#[derive(Debug)]
pub(super) struct Usage {
    pub(super) limit: u64,
    pub(super) live: u64,
    pub(super) peak: u64,
    pub(super) failure: Option<ShardQueryError>,
    pub(super) cache: Cache,
}

#[derive(Clone, Debug)]
pub(super) struct Account(Shared<Mutex<Usage>>);

impl Account {
    pub(super) fn new(limit: u64) -> Result<Self, ShardQueryError> {
        let base = Shared::<Mutex<Usage>>::allocation_layout().size() as u64;
        if base > limit {
            return Err(ShardQueryError::Capacity);
        }
        Ok(Self(
            Shared::try_new(Mutex::new(Usage {
                limit,
                live: base,
                peak: base,
                failure: None,
                cache: Cache::default(),
            }))
            .map_err(|_| ShardQueryError::Allocation)?,
        ))
    }
    pub(super) fn usage(&self) -> MutexGuard<'_, Usage> {
        purrdf_core::dataset_view::lock_read_state(&self.0)
    }
    pub(super) fn grant(&self) -> Grant {
        self.reclaim(0)
    }
    /// Resume the existing charge of a buffer taken from this account.
    pub(super) fn reclaim(&self, held: usize) -> Grant {
        Grant {
            account: self.clone(),
            held,
        }
    }
    pub(super) fn owned(
        &self,
        bytes: u64,
    ) -> Result<purrdf_core::OwnedWorkspaceReservation<ShardQueryError>, ShardQueryError> {
        // The concrete box survives a payload resize to zero.
        struct Owned {
            payload: Grant,
            _control: Grant,
        }
        impl WorkspaceReservation for Owned {
            type Error = ShardQueryError;
            fn resize(&mut self, bytes: u64) -> Result<(), Self::Error> {
                WorkspaceReservation::resize(&mut self.payload, bytes)
            }
        }
        let mut control = self.grant();
        WorkspaceReservation::resize(&mut control, size_of::<Owned>() as u64)?;
        let mut payload = self.grant();
        WorkspaceReservation::resize(&mut payload, bytes)?;
        let boxed = purrdf_lex::allocation::try_boxed(Owned {
            payload,
            _control: control,
        })
        .map_err(|_| self.fail(ShardQueryError::Allocation))?;
        Ok(boxed)
    }
    pub(super) fn fail(&self, e: ShardQueryError) -> ShardQueryError {
        self.usage().failure.get_or_insert(e).clone()
    }

    pub(super) fn fail_compound(
        &self,
        mut slot: Shared<Option<ShardFailure>>,
        mut failure: ShardFailure,
    ) -> ShardQueryError {
        let mut book = self.usage();
        if let Some(prior) = &book.failure {
            // Grant::resize records the capacity refusal before the storage
            // interface reports AdmissionFailed. Restore that cause when
            // the reader returns it with the attempted ranges.
            let (
                ShardQueryError::Capacity,
                Refusal::Failed(_, error @ SnapshotError::Storage(StorageError::AdmissionFailed)),
            ) = (prior, &mut failure.cause)
            else {
                return prior.clone();
            };
            *error = SnapshotError::Capacity;
        }
        // compose moves its sole owner here. Only a view of the initialized
        // payload escapes, so sharing the error never copies or allocates.
        *slot.get_mut().expect("unpublished failure slot") = Some(failure);
        let cause = slot.into_view(|value| value.as_ref().expect("initialized above"));
        book.failure
            .insert(ShardQueryError::Compound(cause))
            .clone()
    }

    /// Transfer native scan scratch to the account's one retained failure.
    pub(super) fn retain_missing<T>(
        &self,
        entries: Vec<T>,
        error: impl FnOnce(Shared<Vec<T>>) -> ShardQueryError,
    ) -> ShardQueryError {
        let mut grant = self.grant();
        let mut memory = grant.memory();
        // A Vec's allocated capacity is a valid array layout.
        let bytes = entries.capacity() * size_of::<T>();
        if let Err(e) = memory
            .add_bytes(bytes)
            .and_then(|()| memory.add_bytes(Shared::<Vec<T>>::allocation_layout().size()))
        {
            return self.fail(e.into());
        }
        let Ok(entries) = Shared::try_new(entries) else {
            return self.fail(ShardQueryError::Allocation);
        };
        self.usage()
            .failure
            .get_or_insert_with(|| {
                // Usage owns these bytes until it drops. Transfer the charge without
                // storing a grant inside its own account.
                grant.held = 0;
                error(entries)
            })
            .clone()
    }
}

#[derive(Debug)]
pub(super) struct Grant {
    pub(super) account: Account,
    held: usize,
}

impl Grant {
    /// Transfer a live row buffer to the account's cache without nesting an
    /// account reference inside its own mutex.
    pub(super) fn transfer(&mut self) -> usize {
        core::mem::take(&mut self.held)
    }

    pub(super) fn memory(&mut self) -> Memory<'_, Self> {
        let live = self.held;
        Memory::resume(self, live)
    }
}

impl WorkspaceReservation for Grant {
    type Error = ShardQueryError;
    fn resize(&mut self, bytes: u64) -> Result<(), Self::Error> {
        let requested =
            usize::try_from(bytes).map_err(|_| self.account.fail(ShardQueryError::Capacity))?;
        let mut book = self.account.usage();
        if requested > self.held {
            if let Some(error) = &book.failure {
                return Err(error.clone());
            }
            let growth = bytes - self.held as u64;
            if growth > book.limit - book.live {
                let refund = book.cache.evict();
                book.live -= refund;
            }
            if growth > book.limit - book.live {
                return Err(book.failure.insert(ShardQueryError::Capacity).clone());
            }
        }
        book.live = book.live - self.held as u64 + bytes;
        book.peak = book.peak.max(book.live);
        drop(book);
        self.held = requested;
        Ok(())
    }
}
impl Admission for Grant {
    fn resize(&mut self, bytes: usize) -> Result<(), StorageError> {
        WorkspaceReservation::resize(self, bytes as u64).map_err(|_| StorageError::AdmissionFailed)
    }
}
impl Drop for Grant {
    fn drop(&mut self) {
        self.account.usage().live -= self.held as u64;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use purrdf_gts::v2::snapshot::{SnapshotLocation, native::MissingSnapshotBlock};

    #[test]
    fn sticky_missing_evidence_owns_one_charge_and_refuses_a_byte_short() {
        let base = Account::new(u64::MAX).unwrap().usage().live;
        let block = MissingSnapshotBlock {
            location: SnapshotLocation {
                digest: [1; 32],
                start: 80,
                encoded: 64,
                decoded: 32,
            },
            capacity: true,
        };
        for fits in [true, false] {
            let mut entries = Vec::with_capacity(4);
            entries.push(block);
            let bytes = (entries.capacity() * size_of::<MissingSnapshotBlock>()
                + Shared::<Vec<MissingSnapshotBlock>>::allocation_layout().size())
                as u64;
            let account = Account::new(base + bytes - u64::from(!fits)).unwrap();
            let error = account.retain_missing(entries, ShardQueryError::Missing);
            if fits {
                assert!(
                    matches!(error, ShardQueryError::Missing(ref found) if found[..] == [block])
                );
                let details = purrdf_testkit::error_capture::Capture::read(&error);
                let record = &details.records("entries")[0];
                use purrdf_hash::error::ErrorValue;
                assert!(matches!(
                    record.field("capacity"),
                    ErrorValue::Boolean(true)
                ));
                assert!(
                    matches!(record.child("location").field("digest"), ErrorValue::Bytes(pin) if pin == block.location.digest)
                );
                assert!(matches!(
                    account.fail(ShardQueryError::Interrupted),
                    ShardQueryError::Missing(_)
                ));
                assert_eq!(account.usage().live, base + bytes);
            } else {
                assert!(matches!(error, ShardQueryError::Capacity));
                assert_eq!(account.usage().live, base);
            }
        }
    }
}
