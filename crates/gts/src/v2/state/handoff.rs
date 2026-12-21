// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Independent admission, full-image comparison and a conditional switch.
//! A valid installation alone never advances an external witness.

use super::{
    Candidate, Charges, Digest, EpochKey, Error, Failure, Frozen, Head, Mapping, Meter, Protection,
    Release, Resource, ValueName,
};

/// Independently granted relationship between two signed releases.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin<'a> {
    /// Continue the same instance at the next epoch with this complete map.
    Continue(&'a [Mapping<'a>]),
    /// Create a distinct instance from the exact image at epoch zero.
    Clone,
}

impl Origin<'_> {
    fn same_grant(self, other: Self) -> bool {
        match (self, other) {
            (Self::Continue(a), Self::Continue(b)) => std::ptr::eq(a, b),
            (Self::Clone, Self::Clone) => true,
            _ => false,
        }
    }
}

/// The identities authorized under one replacement fence. The host must
/// retain the old object and protect the private candidate separately.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Switch {
    /// Independent source witness, including its manifest.
    pub source: Head,
    /// Strict P7 checkpoints for the exact source and successor prefixes.
    pub checkpoints: [Digest; 2],
    /// Preparation used a separately authenticated immutable export.
    pub restored: bool,
    /// New immutable release.
    pub release: Digest,
    /// New definition, including geometry, migration and protection.
    pub definition: ValueName,
    /// New instance. A distinct instance means a clone.
    pub instance: Digest,
    /// New epoch.
    pub epoch: u64,
    /// Source slot key identifier, if protected.
    pub previous_key: Option<Digest>,
    /// New independent slot key identifier, if protected.
    pub key: Option<Digest>,
}

/// Durable reservation held independently of either file. Retain the
/// original source, both file identities and the exact prepared bytes
/// under the same fence until the switch is reconciled.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Reservation {
    /// Exact authorized source and destination.
    pub transition: Switch,
    /// Durable host grant identifying the exact mapping and key assignment.
    pub grant: Digest,
    /// Custodian's independent key and ledger creation record, if private.
    pub creation: Option<Digest>,
    /// Independently pinned old file identity.
    pub old_file: Digest,
    /// Stable identity of the distinct candidate.
    pub new_file: Digest,
    /// Initial candidate head including its exact manifest.
    pub candidate: Head,
    /// Digest and length of the entire prepared file, including both banks.
    pub representation: ValueName,
}

/// Evidence returned under the enforced replacement fence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Witness {
    /// The verified old head is current. There is no pending reservation.
    Original,
    /// The old witness and the exact durable reservation agree.
    Reserved,
    /// The witness names the exact installed candidate, with no pending
    /// reservation. For a clone the old witness remains unchanged.
    Advanced,
}

impl std::fmt::Debug for Switch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Switch").finish_non_exhaustive()
    }
}

impl std::fmt::Debug for Reservation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reservation").finish_non_exhaustive()
    }
}

/// One exclusive replacement fence shared by both files and all writers.
/// Enforce it at the storage boundary, including against delayed writes.
/// Pin both identities and reject every conflicting reservation. Retain
/// both files and withhold all effects on any uncertainty.
pub trait Installation {
    /// Check source currency, both publisher grants, the exact authorized
    /// mapping, stable identities and certified extents. For a private
    /// candidate require independent key creation evidence, separation
    /// from every previous and P8 secret and a new atomic counter ledger.
    /// Check the actual secret assignment even for an immutable export.
    /// Return the stable grant identifier for these exact inputs. Require
    /// the original current witness or the exact reserved or advanced
    /// transition on recovery. Recheck the grant on every mutation.
    ///
    /// # Errors
    /// Reject missing authority, stale evidence and unsupported storage.
    fn authorize(
        &self,
        change: &Switch,
        origin: Origin<'_>,
        creation: Option<Digest>,
    ) -> Result<Digest, Error>;

    /// Verify the pinned identities, grants, fence and exact independently
    /// held heads and reservation under the same authority.
    ///
    /// # Errors
    /// Reject conflicts or any uncertainty about the replacement state.
    fn witness(&self, record: &Reservation) -> Result<Witness, Error>;

    /// Compare the source witness, exclude concurrent transitions and
    /// durably reserve this entire record before installation. Require a
    /// durable independent copy of the exact prepared bytes before reserving.
    ///
    /// # Errors
    /// Reject an expired grant, changed identity or conflicting reservation.
    fn reserve(&mut self, record: &Reservation) -> Result<(), Error>;

    /// Durably install the exact candidate in its distinct file without
    /// discarding old evidence. Recheck the exact reservation under the
    /// fence at the write itself. Allow a restart only if the destination
    /// is absent or demonstrably incomplete from this reserved installation.
    /// Never overwrite a complete, unrelated or ambiguous destination.
    ///
    /// # Errors
    /// Report any write, ordering, identity or durability failure.
    fn install(&mut self, record: &Reservation, bytes: &[u8]) -> Result<(), Error>;

    /// Require the installed identity, exact extent and durability barrier,
    /// then read the entire file afresh at its installed location.
    ///
    /// # Errors
    /// Reject missing or changed bytes, grants, reservation or identity.
    fn reread(&mut self, record: &Reservation, out: &mut [u8]) -> Result<(), Error>;

    /// Conditionally publish the new head and consume this reservation
    /// durably. Preserve the old head for an independent clone.
    ///
    /// # Errors
    /// Reject any conflict, loss of authority or uncertain acknowledgement.
    fn advance(&mut self, record: &Reservation) -> Result<(), Error>;
}

/// A privately initialized successor bound to its original grant.
/// Only the handoff that established the mapping can use this candidate.
pub struct Prepared<'a> {
    candidate: Candidate,
    transition: Switch,
    origin: Origin<'a>,
    grant: Digest,
    creation: Option<Digest>,
}

impl std::fmt::Debug for Prepared<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Prepared").finish_non_exhaustive()
    }
}

impl Prepared<'_> {
    /// Exact candidate bytes. Retain privately under the fence.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        self.candidate.bytes()
    }
}

/// Successful handoff evidence for the authorized verifier. The source
/// head was current under the grant when the switch was reserved. The
/// advanced witness establishes currency at verification time only.
pub struct Evidence<'a> {
    /// Strict P7 acceptance of the exact source and target, in that order.
    pub admissions: [&'a crate::v2::secure::Acceptance; 2],
    /// Verified mapping, or an independent byte-identical clone.
    pub comparison: Origin<'a>,
    /// Source and installed heads, distinct files, verified banks and grant.
    pub installed: Reservation,
    /// The original source head witnessed at reservation.
    pub current_at_reservation: Head,
    /// Witness before checking both installed banks and confirming advancement.
    pub initial_witness: Witness,
    /// Meter revision used for the reported limits and charges.
    pub revision: u64,
    /// Caller limits for the supplied meter.
    pub limits: Charges,
    /// Cumulative charges through successful verification.
    pub charges: Charges,
}

impl std::fmt::Debug for Evidence<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Evidence").finish_non_exhaustive()
    }
}

/// A comparison of independently signed releases and a witnessed export.
/// The caller supplies the authorized mapping outside both files.
pub struct Handoff<'a> {
    admissions: [&'a crate::v2::secure::Acceptance; 2],
    origin: Origin<'a>,
    target: &'a Release<'a>,
    transition: Switch,
}

impl std::fmt::Debug for Handoff<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Handoff").finish_non_exhaustive()
    }
}

impl<'a> Handoff<'a> {
    /// Check the immediate predecessor or an independent clone. Admit both
    /// releases with [`Release::admit_signed`]. Obtain the source through a
    /// witnessed freeze or an independently verified immutable export.
    ///
    /// # Errors
    /// Reject missing publication authority, a changed source, invalid
    /// mapping, key identifier reuse, downgrade or exhausted capacity.
    pub fn compare(
        source: &'a Release<'_>,
        frozen: &Frozen,
        target: &'a Release<'a>,
        origin: Origin<'a>,
        meter: &mut Meter,
    ) -> Result<Self, Error> {
        let head = frozen.head();
        let (old_checkpoint, old) = source.authentication.as_ref().ok_or(Error::Denied)?;
        let (new_checkpoint, new) = target.authentication.as_ref().ok_or(Error::Denied)?;
        if source.admission.release != head.release
            || source.admission.definition != head.definition
        {
            return Err(Error::Mismatch);
        }
        let definition = &target.definition;
        let change = Switch {
            source: head,
            checkpoints: [*old_checkpoint, *new_checkpoint],
            restored: frozen.restored,
            release: target.admission.release,
            definition: target.admission.definition,
            instance: definition.instance,
            epoch: definition.epoch,
            previous_key: source.definition.key,
            key: definition.key,
        };
        if change.previous_key.is_some()
            && (change.key.is_none() || change.previous_key == change.key)
        {
            return Err(Error::Mismatch);
        }
        match origin {
            Origin::Continue(map) => target.check_mapping(source, frozen, map, meter)?,
            Origin::Clone => {
                let [(pin, bytes), _] = frozen.objects();
                if definition.instance == head.instance
                    || definition.epoch != 0
                    || definition.initial != pin
                    || target.assets.bytes(pin, meter)? != bytes
                {
                    return Err(Error::Mismatch);
                }
            }
        }
        Ok(Self {
            origin,
            admissions: [old, new],
            target,
            transition: change,
        })
    }

    /// Prepare the new file privately under current authority. Supply
    /// the old key for a live rotation. With an immutable export the
    /// custodian must establish independence without opening old slots.
    ///
    /// # Errors
    /// Refuse stale or missing authority, key reuse, unknown allowances,
    /// entropy failure or invalid initialization before any installation.
    pub fn prepare(
        &self,
        host: &dyn Installation,
        previous: Option<&EpochKey<'_>>,
        mut protection: Protection<'_, '_>,
        meter: &mut Meter,
    ) -> Result<Prepared<'a>, Error> {
        if !self.transition.restored && previous.is_none() && self.transition.previous_key.is_some()
        {
            return Err(Error::Opaque);
        }
        if let Some(old) = previous {
            old.check(self.transition.previous_key.ok_or(Error::Mismatch)?)?;
            if !old.independent(protection.key().ok_or(Error::Opaque)?) {
                return Err(Error::Mismatch);
            }
        }
        let creation = self.creation(protection.key().as_deref())?;
        let grant = host.authorize(&self.transition, self.origin, creation)?;
        if let Some(key) = protection.key() {
            key.require_fresh()?;
        }
        Ok(Prepared {
            candidate: self.target.initialize(protection, meter)?,
            transition: self.transition,
            origin: self.origin,
            grant,
            creation,
        })
    }

    fn creation(&self, key: Option<&EpochKey<'_>>) -> Result<Option<Digest>, Error> {
        match (self.transition.key, key) {
            (None, None) => Ok(None),
            (Some(name), Some(key)) => {
                key.check(name)?;
                key.creation().map(Some)
            }
            _ => Err(Error::Opaque),
        }
    }

    /// Bind both stable file identities and every byte of the verified
    /// candidate for the independent host journal. This writes no file.
    ///
    /// # Errors
    /// Reject aliased identities, a different candidate or insufficient
    /// resources for full verification.
    pub fn bind(
        &self,
        old_file: Digest,
        new_file: Digest,
        candidate: &Prepared<'_>,
        key: Option<&mut EpochKey<'_>>,
        meter: &mut Meter,
    ) -> Result<Reservation, Error> {
        if old_file == new_file
            || candidate.transition != self.transition
            || !candidate.origin.same_grant(self.origin)
            || candidate.creation != self.creation(key.as_deref())?
        {
            return Err(Error::Mismatch);
        }
        let bytes = candidate.bytes();
        let length = bytes.len() as u64;
        Self::read_cost(meter, length)?;
        let representation = ValueName {
            digest: meter.unit(bytes)?,
            length,
        };
        let verified = self.verify(bytes, key, meter)?;
        Ok(Reservation {
            transition: self.transition,
            creation: candidate.creation,
            grant: candidate.grant,
            old_file,
            new_file,
            candidate: verified,
            representation,
        })
    }

    fn read_cost(meter: &mut Meter, length: u64) -> Result<(), Error> {
        meter.debit(Resource::Work, length)?;
        meter.debit(Resource::Input, length)?;
        meter.debit(Resource::Recovery, length)
    }

    fn verify(
        &self,
        bytes: &[u8],
        key: Option<&mut EpochKey<'_>>,
        meter: &mut Meter,
    ) -> Result<Head, Error> {
        meter.debit(Resource::Work, bytes.len() as u64)?;
        Ok(self.target.read_accessed(bytes, key, true, meter)?.head())
    }

    fn authorize(
        &self,
        host: &dyn Installation,
        record: &Reservation,
        key: Option<&EpochKey<'_>>,
    ) -> Result<(), Error> {
        // A restart may use the exact saved export of a live freeze.
        // Recheck the original preparation grant and every witnessed pin.
        let original = Switch {
            restored: record.transition.restored,
            ..self.transition
        };
        if record.transition != original
            || record.creation != self.creation(key)?
            || host.authorize(&original, self.origin, record.creation)? != record.grant
        {
            return Err(Error::Denied);
        }
        Ok(())
    }

    /// Reserve and install the new file once. On uncertainty use
    /// [`Self::reconcile`] with the independently retained record. Keep
    /// the prepared bytes separately until the installed copy verifies.
    ///
    /// # Errors
    /// Refuse a stale or unrelated proposal before mutation. Keep both
    /// files fenced after any failure beginning with the reservation.
    pub fn publish(
        &self,
        host: &mut dyn Installation,
        record: &Reservation,
        candidate: &Prepared<'_>,
        mut key: Option<&mut EpochKey<'_>>,
        meter: &mut Meter,
    ) -> Result<Evidence<'a>, Failure> {
        use Failure::{Indeterminate, Refused};
        self.authorize(host, record, key.as_deref())
            .map_err(Refused)?;
        let (bound, schedule) = meter
            .record(|meter| {
                self.bind(
                    record.old_file,
                    record.new_file,
                    candidate,
                    key.as_deref_mut(),
                    meter,
                )
            })
            .map_err(Refused)?;
        if bound != *record || host.witness(record).map_err(Refused)? != Witness::Original {
            return Err(Refused(Error::Mismatch));
        }
        Self::check_budget(record, meter, schedule).map_err(Refused)?;
        host.reserve(record).map_err(Indeterminate)?;
        self.install_reserved(host, record, candidate.bytes(), key, meter)
            .map_err(Indeterminate)
    }

    fn check_budget(
        record: &Reservation,
        meter: &Meter,
        schedule: Vec<(Resource, u64)>,
    ) -> Result<(), Error> {
        // Price the exact post-installation verification before the first write.
        let mut budget = meter.preview();
        budget.debit(Resource::Written, record.representation.length)?;
        for (resource, amount) in schedule {
            budget.debit(resource, amount)?;
        }
        Ok(())
    }

    /// Finish an interrupted installation from the exact independently
    /// retained candidate under the original durable reservation. Reacquire
    /// the full fence and establish that installation never completed.
    /// Use [`Self::reconcile`] for an installed file or a lost reply.
    /// No new reservation, encryption or effect is authorized.
    ///
    /// # Errors
    /// Keep both files fenced on any uncertainty, including a different
    /// grant, missing reservation, changed candidate or failed reread.
    pub fn resume_installation(
        &self,
        host: &mut dyn Installation,
        record: &Reservation,
        retained: &[u8],
        mut key: Option<&mut EpochKey<'_>>,
        meter: &mut Meter,
    ) -> Result<Evidence<'a>, Failure> {
        let resume = || {
            self.authorize(host, record, key.as_deref())?;
            if host.witness(record)? != Witness::Reserved {
                return Err(Error::Unproven);
            }
            let pin = record.representation;
            if record.old_file == record.new_file
                || pin.length > self.target.maximum
                || retained.len() as u64 != pin.length
            {
                return Err(Error::Mismatch);
            }
            let ((), schedule) = meter.record(|meter| {
                Self::read_cost(meter, pin.length)?;
                self.check_candidate(record, retained, key.as_deref_mut(), meter)
            })?;
            Self::check_budget(record, meter, schedule)?;
            self.install_reserved(host, record, retained, key, meter)
        };
        resume().map_err(Failure::Indeterminate)
    }

    fn install_reserved(
        &self,
        host: &mut dyn Installation,
        record: &Reservation,
        bytes: &[u8],
        key: Option<&mut EpochKey<'_>>,
        meter: &mut Meter,
    ) -> Result<Evidence<'a>, Error> {
        self.authorize(host, record, key.as_deref())?;
        if host.witness(record)? != Witness::Reserved {
            return Err(Error::Unproven);
        }
        meter.debit(Resource::Written, record.representation.length)?;
        host.install(record, bytes)?;
        self.finish(host, record, key, meter)
    }

    fn check_candidate(
        &self,
        record: &Reservation,
        bytes: &[u8],
        key: Option<&mut EpochKey<'_>>,
        meter: &mut Meter,
    ) -> Result<(), Error> {
        if meter.unit(bytes)? != record.representation.digest {
            return Err(Error::Mismatch);
        }
        if self.verify(bytes, key, meter)? != record.candidate {
            return Err(Error::Unproven);
        }
        Ok(())
    }

    /// Reconcile the exact independently retained journal after a restart
    /// or lost reply. Verify both installed banks before any conditional
    /// advance. An already advanced witness still requires installed bytes.
    /// Never rewrite a file or replay an effect during reconciliation.
    ///
    /// # Errors
    /// Keep both files fenced on conflicting authority, absent reservation,
    /// incomplete installation, failed verification or uncertain advancement.
    pub fn reconcile(
        &self,
        host: &mut dyn Installation,
        record: &Reservation,
        key: Option<&mut EpochKey<'_>>,
        meter: &mut Meter,
    ) -> Result<Evidence<'a>, Failure> {
        self.finish(host, record, key, meter)
            .map_err(Failure::Indeterminate)
    }

    fn finish(
        &self,
        host: &mut dyn Installation,
        record: &Reservation,
        key: Option<&mut EpochKey<'_>>,
        meter: &mut Meter,
    ) -> Result<Evidence<'a>, Error> {
        self.authorize(host, record, key.as_deref())?;
        let pin = record.representation;
        if record.old_file == record.new_file || pin.length > self.target.maximum {
            return Err(Error::Mismatch);
        }
        let state = host.witness(record)?;
        if state == Witness::Original {
            return Err(Error::Unproven);
        }
        Self::read_cost(meter, pin.length)?;
        let size = usize::try_from(pin.length).map_err(|_| Error::Overflow)?;
        let mut bytes = super::protection::Plain(Vec::new());
        bytes.0.try_reserve_exact(size)?;
        bytes.0.resize(size, 0);
        host.reread(record, &mut bytes.0)?;
        self.check_candidate(record, &bytes.0, key, meter)?;
        if host.witness(record)? != state {
            return Err(Error::Unproven);
        }
        if state == Witness::Reserved {
            host.advance(record)?;
        }
        if host.witness(record)? != Witness::Advanced {
            return Err(Error::Unproven);
        }
        Ok(Evidence {
            admissions: self.admissions,
            comparison: self.origin,
            installed: *record,
            current_at_reservation: self.transition.source,
            initial_witness: state,
            revision: Meter::REVISION,
            limits: meter.limits(),
            charges: meter.charges(),
        })
    }
}
