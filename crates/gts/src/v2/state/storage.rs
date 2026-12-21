// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The host implements these operations under one enforced exclusive
//! fence. Neither a timed lease nor an advisory lock proves exclusion.

use super::{Digest, Error, Head, Meter, Request, Resource, protection::Plain, slot::Slot};
use purrdf_model::layout::Span;
use std::io;

/// Every bit an authorized field update can touch.
#[derive(Clone, Copy, Debug)]
pub struct Access {
    /// Schema field ID.
    pub field: u64,
    /// Element index.
    pub index: u64,
    /// Exact logical value bits. Use the span's mask for byte grants.
    pub value: Span,
    /// Optional single presence bit in the same logical image.
    pub presence: Option<Span>,
}

/// File facts observed under the writer fence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FilePin {
    /// Stable storage identity. It cannot be reused while the fence lives.
    pub identity: Digest,
    /// Exact extent of the working file.
    pub length: u64,
    /// Exclusive end of the P11-certified prefix.
    pub protected: u64,
}

/// Authority to recheck under the same fence on each access.
#[derive(Clone, Copy, Debug)]
pub enum Authority<'a> {
    /// Permission to attempt or reconcile the complete original request.
    Edit(&'a Request<'a>),
    /// Permission to export the entire verified generation to its audience.
    Freeze(&'a super::Export),
}

/// One writer lock and one stable object across the entire transaction.
/// Exclude readers and other writers across processes, including delayed
/// writes by a previous holder. Fence uncertain publication until reconciled.
/// Keep an externally witnessed head and effect delivery status separately.
pub trait Storage {
    /// Supply an exact protected version for this authority, or return
    /// none to select full verification. A grant change or unaccounted
    /// write ends the interval. The adapter must enforce continuity at
    /// every write, including during the transition to its new version.
    ///
    /// # Errors
    /// Propagate storage and authority failures without granting reuse.
    fn continuity(&self, _authority: Authority<'_>) -> Result<Option<super::Continuity>, Error> {
        Ok(None)
    }

    /// Check the fence and exact authorized release, definition and file.
    /// Require ordered durability and interrupted-write isolation to the
    /// supplied byte ranges. Authenticate the actor and verify the audience.
    ///
    /// # Errors
    /// Refuse missing guarantees as unsupported and revoked authority as denied.
    fn check(&self, authority: Authority<'_>) -> Result<FilePin, Error>;

    /// Check the complete value and presence masks against the actor's grants.
    ///
    /// # Errors
    /// Deny any access outside those grants.
    fn grant(&self, request: &Request<'_>, access: Access) -> Result<(), Error>;

    /// Grant a pinned runtime and exact capabilities to the actor and
    /// audience in the authenticated request. Bind this grant to the
    /// requested operation, instance, epoch and expected generation. Keep
    /// it valid under the fence and revoke it through [`Self::check`].
    /// A storage host authorizes no guest execution by default.
    ///
    /// # Errors
    /// Deny missing or revoked permissions.
    fn guest(&self, _request: &Request<'_>) -> Result<super::guest::Grant<'_>, Error> {
        Err(Error::Denied)
    }

    /// Require independently witnessed currency before a new write or export.
    /// Compare the exact manifest pin as well as instance, epoch and generation.
    ///
    /// # Errors
    /// Refuse a displaced, unverified or rollbackable head.
    fn current(&self, head: &Head) -> Result<(), Error>;

    /// Read exactly the given extent from storage under the fence. After a
    /// barrier, obtain a fresh durable view without using cached decisions.
    ///
    /// # Errors
    /// Report short reads, stale storage and native read failures.
    fn read(&mut self, position: u64, output: &mut [u8]) -> io::Result<()>;

    /// Enforce the pin and fence at the storage boundary and replace exactly
    /// these bytes. Never touch a neighboring byte even on interruption.
    ///
    /// # Errors
    /// Report lost exclusivity and partial or failed writes.
    fn write(&mut self, pin: FilePin, position: u64, bytes: &[u8]) -> io::Result<()>;

    /// Complete and durably order all preceding writes to the same object.
    ///
    /// # Errors
    /// Report unavailable durability or loss of exclusivity.
    fn barrier(&mut self, pin: FilePin) -> io::Result<()>;
}

pub(super) struct Locked<'a, 'request> {
    pub(super) host: &'a mut dyn Storage,
    pub(super) maximum: u64,
    pub(super) pin: FilePin,
    pub(super) authority: Authority<'request>,
    pub(super) proof: Option<super::Continuity>,
}

pub(super) fn read_failure(cause: io::Error) -> Error {
    match cause.kind() {
        io::ErrorKind::UnexpectedEof | io::ErrorKind::NotFound => Error::ShortRead(cause),
        _ => Error::Storage(cause),
    }
}

impl Locked<'_, '_> {
    pub(super) fn check(&self) -> Result<(), Error> {
        let observed = self.host.check(self.authority)?;
        if observed.protected > self.pin.protected {
            return Err(Error::Denied);
        }
        if observed != self.pin {
            return Err(Error::Mismatch);
        }
        if self.proof.is_some() && self.host.continuity(self.authority)? != self.proof {
            return Err(Error::ContinuityLost);
        }
        Ok(())
    }

    pub(super) fn flush(&mut self) -> Result<(), Error> {
        self.check()?;
        self.host.barrier(self.pin)?;
        self.check()
    }

    pub(super) fn reserve_read(&self, meter: &mut Meter) -> Result<(), Error> {
        self.check()?;
        if self.pin.length > self.maximum {
            return Err(Error::Mismatch);
        }
        meter.debit(Resource::Input, self.pin.length)?;
        meter.debit(Resource::Recovery, self.pin.length)?;
        meter.debit(Resource::Work, self.pin.length)
    }

    pub(super) fn read(&mut self, meter: &mut Meter) -> Result<Plain, Error> {
        self.reserve_read(meter)?;
        let length = usize::try_from(self.pin.length).map_err(|_| Error::Overflow)?;
        let mut bytes = Plain(Vec::new());
        bytes.0.try_reserve_exact(length)?;
        bytes.0.resize(length, 0);
        meter.requested(self.pin.length);
        self.host.read(0, &mut bytes.0).map_err(read_failure)?;
        self.check()?;
        Ok(bytes)
    }

    pub(super) fn compare(
        &mut self,
        start: usize,
        expected: &[u8],
        meter: &mut Meter,
    ) -> Result<(), Error> {
        self.check()?;
        meter.debit(Resource::Input, expected.len() as u64)?;
        meter.debit(Resource::Work, expected.len() as u64)?;
        self.confirm(start, expected, meter)
    }

    pub(super) fn confirm(
        &mut self,
        start: usize,
        expected: &[u8],
        meter: &mut Meter,
    ) -> Result<(), Error> {
        self.check()?;
        let mut found = Plain(Vec::new());
        found.0.try_reserve_exact(expected.len())?;
        found.0.resize(expected.len(), 0);
        meter.requested(expected.len() as u64);
        self.host
            .read(start as u64, &mut found.0)
            .map_err(read_failure)?;
        self.check()?;
        if found.0 != expected {
            return Err(Error::Mismatch);
        }
        Ok(())
    }

    pub(super) fn replace(
        &mut self,
        slot: &Slot,
        file: &mut [u8],
        prefix: usize,
        offset: usize,
        bytes: &[u8],
        meter: &mut Meter,
    ) -> Result<(), Error> {
        use crate::v2::snapshot::transport::HEADER;
        self.compare(prefix, &HEADER, meter)?;
        self.compare(slot.start, &file[slot.start..slot.end], meter)?;
        self.check()?;
        if (offset as u64) < self.pin.protected {
            return Err(Error::Denied);
        }
        let end = offset.checked_add(bytes.len()).ok_or(Error::Overflow)?;
        let destination = file.get_mut(offset..end).ok_or(Error::Incomplete)?;
        meter.debit(Resource::Written, bytes.len() as u64)?;
        meter.submitted(bytes.len() as u64);
        self.host.write(self.pin, offset as u64, bytes)?;
        if let Some(previous) = self.proof {
            let next = self
                .host
                .continuity(self.authority)?
                .ok_or(Error::ContinuityLost)?;
            if previous.fence != next.fence
                || (destination != bytes && previous.version == next.version)
            {
                return Err(Error::ContinuityLost);
            }
            self.proof = Some(next);
        }
        destination.copy_from_slice(bytes);
        meter.copied(bytes.len() as u64);
        Ok(())
    }
}
