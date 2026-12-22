// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Ordered in-place publication. Prepare every slot before mutating the
//! storage object and require a fresh durable recovery to report success.

use super::{
    Action, Bank, Digest, Error, Failure, Head, Meter, Protection, Recovery, Release, Request,
    RequestId, Resource, Revision, Storage,
    decision::Decision,
    protection::{Plain, Writer},
    slot::{Extents, Parts, Slot},
    storage::Locked,
};
use crate::v2::snapshot::transport::HEADER;

/// Local invocation control. The request encoding never contains this flag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// A new request or an ordinary retry.
    Submit,
    /// Resolve an uncertain request without issuing any writes or effects.
    Resolve,
}

/// A durably verified local publication. The host must independently
/// establish witness agreement before using it for dependent effects.
#[derive(Debug)]
pub struct Publication {
    /// Recovered decision and image identity.
    pub head: Head,
    /// Number of changed data coordinates.
    pub changed: usize,
    /// Mutable bytes written, including the 64 integrity bytes per slot.
    pub written: u64,
    /// True for a recovery-only or idempotent reply.
    pub recovered: bool,
    /// Guest result of this new publication. Absent for edits and retries.
    pub execution: Option<super::guest::Results>,
}

struct Update<'a> {
    slot: &'a Slot,
    stored: Plain,
    digest: Digest,
    identifier: Digest,
}

impl<'a> Update<'a> {
    fn prepare(
        slot: &'a Slot,
        file: &[u8],
        opener: &Digest,
        plain: Plain,
        private: &mut Option<Writer<'_, '_>>,
        meter: &mut Meter,
    ) -> Result<Self, Error> {
        let stored = match private {
            Some(writer) => Plain(writer.seal(opener, slot.content(file)?, &plain.0, meter)?),
            None => plain,
        };
        let Parts {
            digest, identifier, ..
        } = slot.prepare(file, &stored.0, opener, meter)?;
        Ok(Self {
            slot,
            stored,
            digest,
            identifier,
        })
    }

    fn write(
        &self,
        locked: &mut Locked<'_, '_>,
        file: &mut [u8],
        prefix: usize,
        meter: &mut Meter,
    ) -> Result<(), Error> {
        let parts = Parts {
            stored: &self.stored.0,
            digest: self.digest,
            identifier: self.identifier,
        };
        for (start, data) in parts.ranges(self.slot) {
            locked.replace(self.slot, file, prefix, start, data, meter)?;
        }
        Ok(())
    }

    fn length(&self) -> u64 {
        self.stored.0.len() as u64 + 64
    }
}

struct Prepared<'a> {
    execution: Option<super::guest::Staged>,
    pages: Vec<Update<'a>>,
    decision: Update<'a>,
    image: Plain,
    generation: u64,
    request: RequestId,
    verification: super::Charges,
}

impl<'a> Prepared<'a> {
    #[expect(
        clippy::too_many_arguments,
        reason = "the optional protected trees accompany the authenticated base and request"
    )]
    fn build(
        release: &Release<'_>,
        base: &'a Recovery,
        request: &Request<'_>,
        file: &[u8],
        identity: RequestId,
        dispatch: Option<super::guest::Dispatch<'_>>,
        roots: Option<&mut super::session::Roots>,
        protection: &mut Protection<'_, '_>,
        meter: &mut Meter,
    ) -> Result<Self, Error> {
        let mut selection = base.decision.advance(request.expected, identity)?;
        meter.debit(Resource::Work, base.image.as_bytes().len() as u64 * 2)?;
        let mut image = Plain(super::copy(base.image.as_bytes())?);
        meter.copied(image.0.len() as u64);
        let execution = match (request.action, dispatch) {
            (Action::Changes(changes), None) => {
                release
                    .fields
                    .edit(&mut image.0, changes, &release.assets, meter)?;
                None
            }
            (Action::Invoke(_), Some(guest)) => Some(guest.run(release, &mut image.0, meter)?),
            _ => return Err(Error::Invalid),
        };
        let previous = meter.charges();
        release.fields.open(&image.0, &release.assets, meter)?;
        let mut verification = meter.charges();
        for (charge, prior) in verification.values.iter_mut().zip(previous.values) {
            *charge -= prior;
        }
        let lengths = &release.definition.pages;
        let mut changed = Vec::new();
        changed.try_reserve_exact(lengths.len())?;
        let mut ids = Vec::new();
        ids.try_reserve_exact(lengths.len())?;
        let mut start = 0;
        for (coordinate, &size) in lengths.iter().enumerate() {
            let end = start + size as usize;
            ids.push(base.pages[coordinate].identifier);
            if image.0[start..end] != base.image.as_bytes()[start..end] {
                let bank = selection.flip(coordinate)?;
                changed.push((base.extents.get(bank, coordinate)?, start..end));
            }
            start = end;
        }
        let decision_slot = base.extents.get(selection.bank, lengths.len())?;
        let mut pages = Vec::new();
        pages.try_reserve_exact(changed.len())?;
        let mut private = protection.reserve(release.definition.key, changed.len() as u64 + 1)?;
        let opener = &base.extents.opener;
        for (slot, range) in changed {
            let mut plain = Plain(Vec::new());
            plain.0.try_reserve_exact(8 + range.len())?;
            plain.0.extend(selection.generation.to_le_bytes());
            plain.0.extend_from_slice(&image.0[range.clone()]);
            meter.copied(range.len() as u64);
            let update = Update::prepare(slot, file, opener, plain, &mut private, meter)?;
            ids[slot.address.coordinate] = update.identifier;
            pages.push(update);
        }
        let plain = Plain(selection.encode_publication(&image.0, &ids, roots, meter)?);
        let decision = Update::prepare(decision_slot, file, opener, plain, &mut private, meter)?;
        Ok(Self {
            execution,
            pages,
            decision,
            image,
            generation: selection.generation,
            request: identity,
            verification,
        })
    }

    fn reserve(
        &self,
        release: &Release<'_>,
        base: &Recovery,
        file: &[u8],
        protected: bool,
        meter: &Meter,
    ) -> Result<(), Error> {
        let mut remaining = meter.preview();
        let lengths = &release.definition.pages;
        let writes = |remaining: &mut Meter, update: &Update<'_>| -> Result<(), Error> {
            for size in [update.stored.0.len(), 32, 32] {
                for compare in [HEADER.len(), update.slot.frame_length()] {
                    remaining.debit(Resource::Input, compare as u64)?;
                    remaining.debit(Resource::Work, compare as u64)?;
                }
                remaining.debit(Resource::Written, size as u64)?;
            }
            Ok(())
        };
        for update in &self.pages {
            writes(&mut remaining, update)?;
        }
        let check_slot =
            |slot: &Slot, logical: usize, remaining: &mut Meter| -> Result<(), Error> {
                slot.price(release.definition.key.is_some(), file, logical, remaining)
            };
        for update in &self.pages {
            let length = update.slot.frame_length() as u64;
            remaining.debit(Resource::Input, length)?;
            remaining.debit(Resource::Work, length)?;
            check_slot(
                update.slot,
                lengths[update.slot.address.coordinate] as usize + 8,
                &mut remaining,
            )?;
        }
        writes(&mut remaining, &self.decision)?;
        remaining.debit(Resource::Input, file.len() as u64)?;
        remaining.debit(Resource::Recovery, file.len() as u64)?;
        remaining.debit(Resource::Work, file.len() as u64)?;
        remaining.hash(HEADER.len() as u64)?;
        for _ in 0..2 * (lengths.len() + 1) {
            remaining.debit(Resource::Work, 1)?;
        }
        super::slot::charge_terminal(&mut remaining)?;
        for bank in [Bank::Zero, Bank::One] {
            check_slot(
                base.extents.get(bank, lengths.len())?,
                Decision::length(base.revision, lengths.len()),
                &mut remaining,
            )?;
        }
        remaining.debit(Resource::Work, self.image.0.len() as u64)?;
        for (coordinate, &length) in lengths.iter().enumerate() {
            // Both physical addresses use the same encoded bank width.
            check_slot(
                base.extents.get(Bank::Zero, coordinate)?,
                length as usize + 8,
                &mut remaining,
            )?;
        }
        let directory = (lengths.len().div_ceil(8) + 32 * lengths.len()) as u64;
        if protected {
            remaining.debit(Resource::Work, directory + self.image.0.len() as u64)?;
        }
        remaining.hash(directory)?;
        remaining.hash(self.image.0.len() as u64)?;
        for resource in [Resource::Fields, Resource::Work] {
            remaining.debit(resource, self.verification[resource])?;
        }
        for _ in 0..self.verification[Resource::References] {
            remaining.debit(Resource::References, 1)?;
        }
        // All other fields in the next manifest keep their encoded widths.
        let width = |n| purrdf_lex::cbor::head::head_len(n) as u64;
        remaining.debit(Resource::Work, super::freeze::MANIFEST_WORK)?;
        remaining.hash(
            base.head.manifest.length - width(base.head.generation) + width(self.generation),
        )?;
        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "installation binds the host, exact local mirror, extents and verification state"
    )]
    fn install(
        self,
        release: &Release<'_>,
        locked: &mut Locked<'_, '_>,
        mirror: &mut Plain,
        extents: &Extents,
        session: &super::Session,
        protection: &mut Protection<'_, '_>,
        meter: &mut Meter,
    ) -> Result<Publication, Error> {
        let prefix = release.prefix.len();
        let file = &mut mirror.0;
        for page in &self.pages {
            page.write(locked, file, prefix, meter)?;
        }
        locked.flush()?;
        for page in &self.pages {
            let slot = page.slot;
            locked.compare(slot.start, &file[slot.start..slot.end], meter)?;
            // Byte equality binds this verification to the physical reread.
            let length = release.definition.pages[slot.address.coordinate] as usize + 8;
            let (id, _) = slot
                .open(file, &extents.opener, &mut protection.key(), length, meter)?
                .ok_or(Error::Invalid)?;
            if id != page.identifier {
                return Err(Error::Invalid);
            }
        }
        self.decision.write(locked, file, prefix, meter)?;
        locked.flush()?;
        let actual = session.read(release, locked, mirror, protection.key(), meter)?;
        locked.check()?;
        if actual.head.generation != self.generation
            || actual.head.identifier != self.decision.identifier
            || actual.head.request != self.request
            || actual.image.as_bytes() != self.image.0
            || actual.degraded
        {
            return Err(Error::Unproven);
        }
        Ok(Publication {
            head: actual.head,
            changed: self.pages.len(),
            written: self.pages.iter().map(Update::length).sum::<u64>() + self.decision.length(),
            recovered: false,
            execution: self.execution.map(|staged| staged.commit(&actual.head)),
        })
    }
}

impl Release<'_> {
    /// Submit one ordered edit or recover its existing receipt under a
    /// live exclusive fence. This entry point delivers no effects. Keep
    /// the original request for any reconciliation.
    ///
    /// # Errors
    /// A refused change or conflict cannot publish a new decision. On an
    /// indeterminate outcome retain the fence and reconcile the exact request.
    pub fn transact(
        &self,
        storage: &mut dyn Storage,
        request: &Request<'_>,
        mode: Mode,
        protection: Protection<'_, '_>,
        meter: &mut Meter,
    ) -> Result<Publication, Failure> {
        super::Session::new(0).transact(self, storage, request, mode, protection, meter)
    }

    pub(super) fn execute(
        &self,
        storage: &mut dyn Storage,
        request: &Request<'_>,
        mode: Mode,
        protection: &mut Protection<'_, '_>,
        meter: &mut Meter,
        session: &mut super::Session,
    ) -> Result<Publication, Failure> {
        let refusing = if mode == Mode::Resolve {
            Failure::Indeterminate
        } else {
            Failure::Refused
        };
        let authority = super::Authority::Edit(request);
        let pin = storage.check(authority).map_err(refusing)?;
        let identify = |meter: &mut Meter| {
            if request.release != self.admission.release
                || request.definition != self.admission.definition
            {
                return Err(refusing(Error::Mismatch));
            }
            request.identity(meter).map_err(refusing)
        };
        let (identity, invocation) = match request.action {
            Action::Invoke(_) if mode == Mode::Resolve => (identify(meter)?, None),
            Action::Invoke(call) => {
                let grant = storage.guest(request).map_err(refusing)?;
                let identity = identify(meter)?;
                let operation = self
                    .operation(call.operation, true, meter)
                    .map_err(refusing)?;
                super::guest::contract(self, &grant, &operation, call, meter).map_err(refusing)?;
                (identity, Some((call, operation)))
            }
            Action::Changes(changes) => {
                let identity = identify(meter)?;
                for &change in changes {
                    meter.debit(Resource::Fields, 1).map_err(refusing)?;
                    let access = self
                        .fields
                        .access(change.field, change.index)
                        .map_err(refusing)?;
                    if change.value.is_none() && access.presence.is_none() {
                        return Err(refusing(Error::Invalid));
                    }
                    storage.grant(request, access).map_err(refusing)?;
                }
                (identity, None)
            }
        };
        let mut locked = Locked {
            host: storage,
            maximum: self.maximum,
            pin,
            authority,
            proof: None,
        };
        session
            .begin(
                &mut locked,
                request,
                mode,
                self.definition.initial.length,
                self.definition.pages.len(),
            )
            .map_err(refusing)?;
        let mut file = session.take_file();
        let first = if mode == Mode::Submit {
            let current = session
                .read(self, &mut locked, &mut file, protection.key(), meter)
                .map_err(refusing)?;
            if current.head.request.invocation == request.invocation
                && current.head.request != identity
            {
                return Err(Failure::Refused(Error::Conflict));
            }
            if current.head.request != identity {
                if current.head.generation != request.expected {
                    return Err(Failure::Refused(Error::Stale));
                }
                if current.revision != Revision::Selected {
                    return Err(Failure::Refused(Error::Unsupported));
                }
                if pin.protected > self.prefix.len() as u64 {
                    return Err(Failure::Refused(Error::Denied));
                }
            }
            Some(current.head)
        } else {
            None
        };
        // Once a matching publication is observed, even a loss of
        // continuity cannot turn this request back into a submission.
        let resolving = first.is_none_or(|head| head.request == identity);
        if resolving {
            session.begin_resolution();
        }
        let before_write = |error| match error {
            Error::ContinuityLost if !resolving => Failure::Refused(error),
            _ => Failure::Indeterminate(error),
        };
        locked.flush().map_err(before_write)?;
        let base = session
            .read(self, &mut locked, &mut file, protection.key(), meter)
            .map_err(before_write)?;
        locked.check().map_err(before_write)?;
        if resolving {
            base.decision
                .retry(request.expected, identity)
                .map_err(|error| {
                    if matches!(error, Error::Conflict) {
                        Failure::Refused(error)
                    } else {
                        Failure::Indeterminate(error)
                    }
                })?;
            return Ok(Publication {
                head: base.head,
                changed: 0,
                written: 0,
                recovered: true,
                execution: None,
            });
        }
        if first != Some(base.head) {
            return Err(Failure::Indeterminate(Error::Unproven));
        }
        locked.host.current(&base.head).map_err(Failure::Refused)?;
        session
            .establish(&locked, request, &base, &file, meter)
            .map_err(Failure::Refused)?;
        let prepared = Prepared::build(
            self,
            &base,
            request,
            &file.0,
            identity,
            invocation.map(|(call, operation)| super::guest::Dispatch {
                storage: locked.host,
                request,
                previous: base.head,
                call,
                operation,
            }),
            session.roots_mut(),
            protection,
            meter,
        )
        .map_err(Failure::Refused)?;
        prepared
            .reserve(self, &base, &file.0, locked.proof.is_some(), meter)
            .map_err(Failure::Refused)?;
        locked.check().map_err(Failure::Refused)?;
        locked.host.current(&base.head).map_err(Failure::Refused)?;
        let written = meter.traffic().written;
        let publication = prepared
            .install(
                self,
                &mut locked,
                &mut file,
                &base.extents,
                session,
                protection,
                meter,
            )
            .map_err(|error| {
                if meter.traffic().written == written {
                    before_write(error)
                } else {
                    Failure::Indeterminate(error)
                }
            })?;
        session
            .finish(&locked, file, &publication.head)
            .map_err(Failure::Indeterminate)?;
        Ok(publication)
    }
}
