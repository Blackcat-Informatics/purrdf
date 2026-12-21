// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Create both complete banks privately before handing any bytes to storage.

use super::{
    Bank, Digest, EpochKey, Error, Geometry, Meter, Recovery, Release, Resource, Revision,
    decision::Decision,
    protection::{Plain, Writer},
    slot::{Address, charge_terminal},
};
use crate::{
    v2::{
        FramePosition,
        snapshot::{opener, transport::HEADER},
        writer::{Buffer, state::Segment},
    },
    writer::RandomnessError,
};
use purrdf_lex::cbor::head;

/// Explicit host inputs for clear or private state publication.
pub enum Protection<'a, 'ledger> {
    /// The definition expressly permits clear slots.
    Clear,
    /// Fresh cryptographic entropy and one independent epoch key.
    Private {
        /// Key and atomic allowances for this instance and epoch.
        key: &'a mut EpochKey<'ledger>,
        /// Return a fresh, independent 32-byte cryptographic salt for
        /// each slot. Fail if the source cannot supply all the bytes.
        entropy: &'a mut dyn FnMut() -> Result<[u8; 32], RandomnessError>,
    },
}

impl std::fmt::Debug for Protection<'_, '_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Clear => "Clear",
            Self::Private { .. } => "Private",
        })
    }
}

impl<'ledger> Protection<'_, 'ledger> {
    pub(super) fn key(&mut self) -> Option<&mut EpochKey<'ledger>> {
        match self {
            Self::Clear => None,
            Self::Private { key, .. } => Some(*key),
        }
    }
    pub(super) fn reserve(
        &mut self,
        expected: Option<Digest>,
        count: u64,
    ) -> Result<Option<Writer<'_, 'ledger>>, Error> {
        match (self, expected) {
            (Self::Clear, None) => Ok(None),
            (Self::Private { key, entropy }, Some(name)) => {
                key.check(name)?;
                Ok(Some(key.reserve(count, *entropy)?))
            }
            (Self::Private { .. }, None) => Err(Error::Mismatch),
            (Self::Clear, Some(_)) => Err(Error::Opaque),
        }
    }
}

/// A verified initial working file for private installation. This result
/// does not acknowledge durability or authorize serving the new file.
pub struct Candidate {
    bytes: Plain,
    positions: Vec<FramePosition>,
    release: Digest,
    definition: super::ValueName,
}

impl std::fmt::Debug for Candidate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Candidate")
            .field("length", &self.bytes.0.len())
            .finish_non_exhaustive()
    }
}

impl Candidate {
    /// Complete file including the unmodified release.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes.0
    }

    /// Absolute physical extents of both banks and the terminal commit.
    #[must_use]
    pub fn positions(&self) -> &[FramePosition] {
        &self.positions
    }

    /// Verify a durable installation reread under the host fence. Keep
    /// the file private until this and the independent witness check pass.
    ///
    /// # Errors
    /// Reject a changed admission, changed byte or invalid bank.
    pub fn verify_installation(
        &self,
        release: &Release<'_>,
        installed: &[u8],
        key: Option<&mut EpochKey<'_>>,
        meter: &mut Meter,
    ) -> Result<Recovery, Error> {
        if self.release != release.admission.release
            || self.definition != release.admission.definition
        {
            return Err(Error::Mismatch);
        }
        meter.debit(Resource::Work, installed.len() as u64)?;
        if installed != self.bytes() {
            return Err(Error::Mismatch);
        }
        release.read_generation(installed, key, true, meter)
    }
}

struct Builder<'a, 'key, 'ledger> {
    geometry: Geometry<'a>,
    opener: Digest,
    segment: Segment<'a>,
    private: Option<Writer<'key, 'ledger>>,
}

impl Builder<'_, '_, '_> {
    fn add(
        &mut self,
        bank: Bank,
        coordinate: usize,
        plain: &[u8],
        meter: &mut Meter,
    ) -> Result<Digest, Error> {
        let address = Address::new(&self.geometry, bank, coordinate)?;
        let mut content = Buffer::default();
        address.content(&self.geometry, &mut content)?;
        let content = content.into_inner();
        let sealed;
        let bytes = if let Some(private) = &mut self.private {
            sealed = private.seal(&self.opener, &content, plain, meter)?;
            &sealed[..]
        } else {
            plain
        };
        if bytes.len() != address.length {
            return Err(Error::Invalid);
        }
        let length = bytes.len() as u64;
        meter.debit(Resource::Work, length)?;
        meter.hash(length)?;
        meter.hash(35 + 3 + content.len() as u64 + head::head_len(length) as u64 + 34)?;
        Ok(self.segment.push(&content, bytes)?)
    }

    fn write(
        mut self,
        initial: &[u8],
        meter: &mut Meter,
    ) -> Result<(usize, Vec<FramePosition>), Error> {
        let count = self.geometry.pages.len();
        let mut identifiers = Vec::new();
        identifiers.try_reserve_exact(count)?;
        let selection = Decision::initial(count)?;
        for bank in [Bank::Zero, Bank::One] {
            let mut remaining = initial;
            for coordinate in 0..count {
                let size = self.geometry.pages[coordinate] as usize;
                let (bytes, rest) = remaining.split_at_checked(size).ok_or(Error::Invalid)?;
                remaining = rest;
                let mut plain = Plain(Vec::new());
                plain.0.try_reserve_exact(size + 8)?;
                plain.0.extend(0_u64.to_le_bytes());
                plain.0.extend_from_slice(bytes);
                let id = self.add(bank, coordinate, &plain.0, meter)?;
                if bank == Bank::Zero {
                    identifiers.push(id);
                }
            }
            if !remaining.is_empty() {
                return Err(Error::Invalid);
            }
            let decision = Plain(selection.encode(initial, &identifiers, meter)?);
            self.add(bank, count, &decision.0, meter)?;
        }
        charge_terminal(meter)?;
        Ok(self.segment.finish()?)
    }
}

impl Release<'_> {
    /// Construct and verify a private candidate for a fresh revision 2
    /// working file. Both initial decisions select bank zero. Reserve every
    /// private encryption before using the first salt.
    ///
    /// # Errors
    /// Reject missing protection, capacity, construction or verification
    /// failures. The caller must preserve the release and independently
    /// verify the durable installation before publication.
    pub fn initialize(
        &self,
        mut protection: Protection<'_, '_>,
        meter: &mut Meter,
    ) -> Result<Candidate, Error> {
        let geometry = self.geometry(Revision::Selected);
        let count = 2 * (geometry.pages.len() as u64 + 1);
        let initial = self.assets.bytes(geometry.initial, meter)?;
        meter.debit(Resource::Pages, count)?;
        meter.debit(
            Resource::Work,
            self.prefix.len() as u64 + 2 * geometry.initial.length,
        )?;
        meter.hash(HEADER.len() as u64)?;
        let opener = opener();
        meter.debit(Resource::Work, self.maximum)?;
        let length = usize::try_from(self.maximum).map_err(|_| Error::Overflow)?;
        let mut bytes = Plain(Vec::new());
        bytes.0.try_reserve_exact(length)?;
        let private = protection.reserve(geometry.key, count)?;
        bytes.0.resize(length, 0);
        let segment = Segment::new(&mut bytes.0, self.prefix, opener)?;
        let (written, positions) = Builder {
            geometry,
            opener,
            segment,
            private,
        }
        .write(initial, meter)?;
        bytes.0.truncate(written);
        let verified = self.read_generation(&bytes.0, protection.key(), true, meter)?;
        verified.extents.check_positions(&positions)?;
        Ok(Candidate {
            bytes,
            positions,
            release: self.admission.release,
            definition: self.admission.definition,
        })
    }
}
