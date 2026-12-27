// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P12 resource schedule. Debit the entire next operation before access.

use super::{Digest, Error};
use crate::v2::read::{ReadStop, StageTag};
use std::sync::Mutex;

// Whole reads borrow shared key inputs. Keep their independent P12
// budget scoped to that one read, preserving the first native refusal.
#[derive(Debug)]
pub(super) struct Verification<'a>(Mutex<(&'a mut Meter, Option<Error>)>);

impl<'a> Verification<'a> {
    pub(super) const fn new(meter: &'a mut Meter) -> Self {
        Self(Mutex::new((meter, None)))
    }

    pub(super) fn finish(self) -> Result<(), Error> {
        let (_, refusal) = self.0.into_inner().map_err(|_| Error::Unproven)?;
        refusal.map_or(Ok(()), Err)
    }
}

impl crate::v2::signature::VerificationBudget for Verification<'_> {
    fn hash(&self, length: u64) -> Result<(), ReadStop> {
        let stop = ReadStop::budget(StageTag::SignatureVerification);
        let mut state = self.0.lock().map_err(|_| stop)?;
        if state.1.is_some() {
            return Err(stop);
        }
        if let Err(cause) = state.0.hash(length) {
            state.1 = Some(cause);
            drop(state);
            return Err(stop);
        }
        drop(state);
        Ok(())
    }
}

/// A separately bounded operation resource.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum Resource {
    /// Input bytes fetched, including repeated reads.
    Input,
    /// Decoded bytes inspected.
    Decoded,
    /// Logical pages visited.
    Pages,
    /// Fields parsed, validated or accessed.
    Fields,
    /// Release references traversed.
    References,
    /// P12 message bytes hashed, including authenticated data. The P7
    /// reader has its own limits. Internal model handles count as work.
    Hashed,
    /// Cryptographic operations, counting each component separately.
    Crypto,
    /// Bytes submitted for writing.
    Written,
    /// Input bytes fetched during recovery.
    Recovery,
    /// Parsing, sorting, copying and initialization work. Compilation
    /// reserves a bound on run pairs and sparse overlap candidates.
    Work,
}

impl thin_rust_error::StructuredError for Resource {
    thin_rust_error::error_visit! {
        Input => "gts-state-input" {},
        Decoded => "gts-state-decoded" {},
        Pages => "gts-state-pages" {},
        Fields => "gts-state-fields" {},
        References => "gts-state-references" {},
        Hashed => "gts-state-hashed" {},
        Crypto => "gts-state-crypto" {},
        Written => "gts-state-written" {},
        Recovery => "gts-state-recovery" {},
        Work => "gts-state-work" {},
    }
}

/// Measured operation charges or explicit caller ceilings in resource order.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Charges {
    /// Input, decoded, pages, fields, references, hashed, crypto, written,
    /// recovery and work, respectively.
    pub values: [u64; 10],
}

impl std::ops::Index<Resource> for Charges {
    type Output = u64;
    fn index(&self, resource: Resource) -> &u64 {
        &self.values[resource as usize]
    }
}

impl std::ops::IndexMut<Resource> for Charges {
    fn index_mut(&mut self, resource: Resource) -> &mut u64 {
        &mut self.values[resource as usize]
    }
}

/// Accumulated P12 work. Start a fresh meter per operation and preserve it on failure.
/// P7 read capacity applies independently.
#[derive(Debug)]
pub struct Meter {
    limits: Charges,
    used: Charges,
    pub(super) guest: Option<super::guest::Budget>,
    traffic: super::Traffic,
    schedule: Option<Vec<(Resource, u64)>>,
}

impl Meter {
    /// Revision of the debit order for the P12 state operations.
    pub const REVISION: u64 = 1;
    /// Begin an operation under the supplied ceilings.
    #[must_use]
    pub const fn new(limits: Charges) -> Self {
        Self {
            limits,
            used: Charges { values: [0; 10] },
            guest: None,
            traffic: super::Traffic::empty(),
            schedule: None,
        }
    }

    /// The limits for this operation.
    #[must_use]
    pub const fn limits(&self) -> Charges {
        self.limits
    }

    /// Accepted charges, including any repeated accesses, even after a refusal.
    #[must_use]
    pub const fn charges(&self) -> Charges {
        self.used
    }

    /// Accepted debits for guest execution, including a refused attempt.
    /// Returns none when no guest meter was entered.
    #[must_use]
    pub const fn guest_charges(&self) -> Option<super::guest::Budget> {
        self.guest
    }

    pub(super) fn reserve(&self, resource: Resource, amount: u64) -> Result<u64, Error> {
        let requested = self.used[resource]
            .checked_add(amount)
            .ok_or(Error::Overflow)?;
        if requested > self.limits[resource] {
            return Err(Error::Capacity {
                resource,
                requested,
            });
        }
        Ok(requested)
    }

    pub(super) fn replay(&mut self, state: crate::v2::references::NamedState) -> Result<(), Error> {
        self.debit(
            Resource::Work,
            u64::try_from(state.replay_work).map_err(|_| Error::Overflow)?,
        )
    }

    pub(super) fn debit(&mut self, resource: Resource, amount: u64) -> Result<(), Error> {
        let total = self.reserve(resource, amount)?;
        if let Some(schedule) = &mut self.schedule {
            schedule.try_reserve(1)?;
            schedule.push((resource, amount));
        }
        self.used[resource] = total;
        Ok(())
    }

    pub(super) const fn preview(&self) -> Self {
        Self {
            limits: self.limits,
            used: self.used,
            guest: self.guest,
            traffic: super::Traffic::empty(),
            schedule: None,
        }
    }

    // Keep the precise debit order for a second walk of the same bytes.
    // A speculative preflight never contributes to this record.
    pub(super) fn record<T>(
        &mut self,
        operation: impl FnOnce(&mut Self) -> Result<T, Error>,
    ) -> Result<(T, Vec<(Resource, u64)>), Error> {
        self.schedule = Some(Vec::new());
        let result = operation(self);
        let schedule = self.schedule.take().ok_or(Error::Invalid)?;
        Ok((result?, schedule))
    }

    pub(super) fn hash(&mut self, length: u64) -> Result<(), Error> {
        self.debit(Resource::Hashed, length)?;
        self.debit(Resource::Crypto, 1)?;
        self.traffic.hashed += length;
        Ok(())
    }

    pub(super) fn reused(
        &mut self,
        logical: impl FnOnce(&mut Self) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let before = self.traffic.hashed;
        let result = logical(self);
        self.traffic.hashed = before;
        result
    }

    pub(super) const fn traffic(&self) -> super::Traffic {
        self.traffic
    }

    pub(super) const fn requested(&mut self, count: u64) {
        self.traffic.read += count;
    }

    pub(super) const fn submitted(&mut self, count: u64) {
        self.traffic.written += count;
    }

    pub(super) const fn copied(&mut self, count: u64) {
        self.traffic.copied += count;
    }

    pub(super) fn unit(&mut self, bytes: &[u8]) -> Result<Digest, Error> {
        self.hash(bytes.len() as u64)?;
        Ok(crate::v2::rdf::unit_digest(bytes))
    }
}
