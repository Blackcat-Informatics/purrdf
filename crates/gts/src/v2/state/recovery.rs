// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Walk both physical banks but authenticate only the decisions and the
//! winning directory. A pinned copy has no inherent currency or authority.

use super::{
    Bank, Digest, EpochKey, Error, Geometry, Meter, Release, RequestId, Resource, Revision,
    decision::Decision,
    protection::Plain,
    slot::{self, Extents, Slot},
};

/// Identity and last modification of one selected page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectedPage {
    /// Physical bank containing this page.
    pub bank: Bank,
    /// Last generation that changed its logical bytes.
    pub generation: u64,
    /// Physical frame identifier under the working opener.
    pub identifier: Digest,
}

/// A locally verified generation. Currency requires a separate witness
/// and durability requires a barrier followed by a new verified read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Head {
    /// Named immutable release.
    pub release: Digest,
    /// Exact definition for this instance and epoch.
    pub definition: super::ValueName,
    /// State instance.
    pub instance: Digest,
    /// Layout epoch.
    pub epoch: u64,
    /// Selected generation.
    pub generation: u64,
    /// Selected decision frame identifier.
    pub identifier: Digest,
    /// P4 digest of the complete logical image.
    pub image: Digest,
    /// Exact unsigned frozen manifest pin without a graph or projection.
    /// A different pin at equal instance, epoch and generation is invalid.
    pub manifest: super::ValueName,
    /// Last committed request, or the initial all-zero pair.
    pub request: RequestId,
}

/// One complete verified selection. It retains the logical image privately
/// until an authorized read, edit or freeze. Discarded bytes are wiped.
pub struct Recovery {
    pub(super) revision: Revision,
    pub(super) head: Head,
    pub(super) degraded: bool,
    pub(super) extents: Extents,
    pub(super) decision: Decision,
    pub(super) pages: Vec<SelectedPage>,
    pub(super) image: purrdf_model::layout::StateImage<Plain>,
    pub(super) manifest: Plain,
}

impl std::fmt::Debug for Recovery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Recovery")
            .field("revision", &self.revision)
            .field("degraded", &self.degraded)
            .finish_non_exhaustive()
    }
}

impl Recovery {
    /// Local selection. Never use the file as its own witness.
    #[must_use]
    pub const fn head(&self) -> Head {
        self.head
    }

    /// Slot format shared by both banks.
    #[must_use]
    pub const fn revision(&self) -> Revision {
        self.revision
    }

    /// Exactly one decision failed outer integrity or authentication.
    #[must_use]
    pub const fn lost_redundancy(&self) -> bool {
        self.degraded
    }

    /// The selected pages in coordinate order.
    #[must_use]
    pub fn pages(&self) -> &[SelectedPage] {
        &self.pages
    }

    /// Total mutable payload, payload digest and identifier bytes over both banks.
    #[must_use]
    pub const fn reserved(&self) -> u64 {
        self.extents.reserved
    }
}

struct Snapshot<'a> {
    input: &'a [u8],
    extents: Extents,
    geometry: Geometry<'a>,
}

impl Slot {
    pub(super) fn price(
        &self,
        private: bool,
        input: &[u8],
        logical: usize,
        meter: &mut Meter,
    ) -> Result<(), Error> {
        meter.debit(Resource::Pages, 1)?;
        meter.hash(self.address.length as u64)?;
        meter.hash(self.identity_length())?;
        meter.debit(Resource::Decoded, logical as u64)?;
        meter.debit(Resource::Work, self.address.length as u64)?;
        if private {
            super::protection::reserve_open(meter, self.content(input)?.len(), logical)?;
        }
        Ok(())
    }

    pub(super) fn open(
        &self,
        input: &[u8],
        opener: &Digest,
        key: &mut Option<&mut EpochKey<'_>>,
        length: usize,
        meter: &mut Meter,
    ) -> Result<Option<(Digest, Plain)>, Error> {
        meter.debit(Resource::Pages, 1)?;
        let Some(parts) = self.verify(input, opener, meter)? else {
            return Ok(None);
        };
        self.open_verified(input, opener, key, length, &parts, meter)
    }

    pub(super) fn open_verified(
        &self,
        input: &[u8],
        opener: &Digest,
        key: &mut Option<&mut EpochKey<'_>>,
        length: usize,
        parts: &slot::Parts<'_>,
        meter: &mut Meter,
    ) -> Result<Option<(Digest, Plain)>, Error> {
        meter.debit(Resource::Decoded, length as u64)?;
        meter.debit(Resource::Work, parts.stored.len() as u64)?;
        let plain = if let Some(key) = key {
            let Some(bytes) =
                key.open(opener, self.content(input)?, parts.stored, length, meter)?
            else {
                if self.address.decision {
                    key.decision_loss(self.address.bank);
                }
                return Ok(None);
            };
            bytes
        } else {
            if parts.stored.len() != length {
                return Err(Error::Invalid);
            }
            let clear = Plain(super::copy(parts.stored)?);
            meter.copied(parts.stored.len() as u64);
            clear
        };
        Ok(Some((parts.identifier, plain)))
    }
}

impl Snapshot<'_> {
    fn decision(
        &self,
        bank: Bank,
        key: &mut Option<&mut EpochKey<'_>>,
        meter: &mut Meter,
    ) -> Result<Option<Decision>, Error> {
        let count = self.geometry.pages.len();
        let slot = self.extents.get(bank, count)?;
        let length = Decision::length(self.geometry.revision, count);
        slot.open(self.input, &self.extents.opener, key, length, meter)?
            .map(|(id, plain)| Decision::decode(bank, id, &plain.0, &self.geometry))
            .transpose()
    }

    fn page(
        &self,
        bank: Bank,
        coordinate: usize,
        key: &mut Option<&mut EpochKey<'_>>,
        meter: &mut Meter,
    ) -> Result<(SelectedPage, Plain), Error> {
        let slot = self.extents.get(bank, coordinate)?;
        let length = self.geometry.pages[coordinate] as usize + 8;
        let (identifier, bytes) = slot
            .open(self.input, &self.extents.opener, key, length, meter)?
            .ok_or(Error::Invalid)?;
        let generation = u64::from_le_bytes(*bytes.0.first_chunk().ok_or(Error::Invalid)?);
        Ok((
            SelectedPage {
                bank,
                generation,
                identifier,
            },
            bytes,
        ))
    }

    fn select(
        self,
        release: &Release<'_>,
        initial: bool,
        roots: Option<&super::session::Roots>,
        key: &mut Option<&mut EpochKey<'_>>,
        meter: &mut Meter,
    ) -> Result<Recovery, Error> {
        let left = self.decision(Bank::Zero, key, meter)?;
        let right = self.decision(Bank::One, key, meter)?;
        let degraded = left.is_none() || right.is_none();
        if initial
            && (degraded
                || left.as_ref().is_some_and(|d| d.generation != 0)
                || right.as_ref().is_some_and(|d| d.generation != 0))
        {
            return Err(Error::Invalid);
        }
        let decision = Decision::winner([left, right])?;
        let mut pages = Vec::new();
        let mut ids = Vec::new();
        let count = self.geometry.pages.len();
        pages.try_reserve_exact(count)?;
        ids.try_reserve_exact(count)?;
        let mut image = Plain(Vec::new());
        let size = usize::try_from(self.geometry.initial.length).map_err(|_| Error::Overflow)?;
        meter.debit(Resource::Work, size as u64)?;
        image.0.try_reserve_exact(size)?;
        for coordinate in 0..count {
            let bank = decision.selected(coordinate)?;
            let length = self.geometry.pages[coordinate] as usize;
            if let Some((page, bytes)) = roots
                .map(|retained| retained.page(coordinate, bank, image.0.len(), length))
                .transpose()?
                .flatten()
            {
                let slot = self.extents.get(bank, coordinate)?;
                meter.reused(|cost| {
                    slot.price(self.geometry.key.is_some(), self.input, length + 8, cost)
                })?;
                decision.page_generation(page.generation)?;
                pages.push(page);
                ids.push(page.identifier);
                image.0.extend_from_slice(bytes);
                meter.copied(length as u64);
                continue;
            }
            let (page, bytes) = self.page(bank, coordinate, key, meter)?;
            decision.page_generation(page.generation)?;
            if initial {
                let (other, copy) = self.page(bank.other(), coordinate, key, meter)?;
                if other.generation != 0 || copy.0 != bytes.0 {
                    return Err(Error::Invalid);
                }
            }
            pages.push(page);
            ids.push(page.identifier);
            image.0.extend_from_slice(&bytes.0[8..]);
            meter.copied(length as u64);
        }
        if let Some(roots) = roots {
            roots.verify(&decision, &image.0, &ids, meter)?;
        } else {
            decision.verify(&image.0, &ids, meter)?;
        }
        let image = release.fields.open(image, &release.assets, meter)?;
        let (manifest, pin) = release.manifest(decision.generation, decision.image, meter)?;
        let head = Head {
            release: self.geometry.release,
            definition: self.geometry.definition,
            instance: release.definition.instance,
            epoch: release.definition.epoch,
            generation: decision.generation,
            identifier: decision.identifier,
            image: decision.image,
            manifest: pin,
            request: decision.request,
        };
        Ok(Recovery {
            manifest,
            revision: self.geometry.revision,
            head,
            degraded,
            extents: self.extents,
            decision,
            pages,
            image,
        })
    }
}

impl Release<'_> {
    /// Recover a complete authorized snapshot under a shared or exclusive
    /// lock, or use an immutable copy taken under that lock. The caller
    /// must hold a disclosure grant for the reported selection metadata.
    ///
    /// # Errors
    /// Reject extent, authority, limit, integrity or layout failures. A
    /// damaged page in the selected directory never triggers fallback.
    pub fn recover(
        &self,
        input: &[u8],
        key: Option<&mut EpochKey<'_>>,
        meter: &mut Meter,
    ) -> Result<Recovery, Error> {
        self.read_generation(input, key, false, meter)
    }

    pub(super) fn read_generation(
        &self,
        input: &[u8],
        key: Option<&mut EpochKey<'_>>,
        initial: bool,
        meter: &mut Meter,
    ) -> Result<Recovery, Error> {
        meter.debit(Resource::Input, input.len() as u64)?;
        meter.debit(Resource::Recovery, input.len() as u64)?;
        meter.debit(Resource::Work, input.len() as u64)?;
        self.read_accessed(input, key, initial, meter)
    }

    pub(super) fn read_accessed(
        &self,
        input: &[u8],
        key: Option<&mut EpochKey<'_>>,
        initial: bool,
        meter: &mut Meter,
    ) -> Result<Recovery, Error> {
        self.walk(input, key, initial, None, meter)
    }

    pub(super) fn walk(
        &self,
        input: &[u8],
        mut key: Option<&mut EpochKey<'_>>,
        initial: bool,
        protected: Option<(&super::session::Roots, &mut super::storage::Locked<'_, '_>)>,
        meter: &mut Meter,
    ) -> Result<Recovery, Error> {
        if input.get(..self.prefix.len()).ok_or(Error::Incomplete)? != self.prefix {
            return Err(Error::Mismatch);
        }
        let revision = slot::revision(input, self.prefix.len())?;
        if initial && revision != Revision::Selected {
            return Err(Error::Unsupported);
        }
        let geometry = self.geometry(revision);
        let extents = Extents::walk(input, self.prefix.len(), &geometry, meter)?;
        let roots = if let Some((roots, locked)) = protected {
            roots.confirm(input, locked, &extents, meter)?;
            Some(roots)
        } else {
            None
        };
        match (geometry.key, key.as_ref()) {
            (Some(name), Some(epoch)) => epoch.check(name)?,
            (Some(_), None) => return Err(Error::Opaque),
            (None, Some(_)) => return Err(Error::Mismatch),
            (None, None) => {}
        }
        Snapshot {
            input,
            extents,
            geometry,
        }
        .select(self, initial, roots, &mut key, meter)
    }
}
