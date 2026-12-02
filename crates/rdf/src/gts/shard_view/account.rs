// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use purrdf_core::WorkspaceReservation;
use purrdf_lex::allocation::{Admission, Memory, Shared, StorageError};
use std::sync::{Mutex, MutexGuard};

use super::ShardQueryError;

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Debug)]
pub(super) struct Usage {
    pub(super) limit: u64,
    pub(super) live: u64,
    pub(super) peak: u64,
    pub(super) failure: Option<ShardQueryError>,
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
            }))
            .map_err(|_| ShardQueryError::Allocation)?,
        ))
    }
    pub(super) fn usage(&self) -> MutexGuard<'_, Usage> {
        lock(&self.0)
    }
    pub(super) fn grant(&self) -> Grant {
        Grant {
            account: self.clone(),
            held: 0,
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
}

#[derive(Debug)]
pub(super) struct Grant {
    account: Account,
    held: usize,
}

impl Grant {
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
        let rest = book.live - self.held as u64;
        if requested > self.held {
            if let Some(error) = &book.failure {
                return Err(error.clone());
            }
            if bytes > book.limit - rest {
                return Err(book.failure.insert(ShardQueryError::Capacity).clone());
            }
        }
        book.live = rest + bytes;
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
