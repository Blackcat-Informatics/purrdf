// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P12 decision fields and recovery selection. Integrity of each slot is
//! established before parsing its local fields. Only the winner names data.

use super::{Bank, Digest, Error, Geometry, Meter, RequestId, Revision, protection::Plain};

const PREFIX: usize = 136;

pub(super) struct Decision {
    pub(super) bank: Bank,
    pub(super) identifier: Digest,
    pub(super) generation: u64,
    pub(super) image: Digest,
    pub(super) request: RequestId,
    pub(super) directory: Digest,
    pub(super) selection: Plain,
}

fn take<const N: usize>(bytes: &mut &[u8]) -> Result<[u8; N], Error> {
    let (head, tail) = bytes.split_first_chunk().ok_or(Error::Invalid)?;
    *bytes = tail;
    Ok(*head)
}

impl Decision {
    pub(super) fn check_request(
        generation: u64,
        image: Digest,
        request: RequestId,
        initial: Digest,
    ) -> Result<(), Error> {
        if generation == 0 {
            if image != initial || request != RequestId::ZERO {
                return Err(Error::Invalid);
            }
        } else if request.invocation == [0; 32] {
            return Err(Error::Invalid);
        }
        Ok(())
    }

    pub(super) const fn length(revision: Revision, pages: usize) -> usize {
        match revision {
            Revision::WholeBank => PREFIX,
            Revision::Selected => PREFIX + pages.div_ceil(8),
        }
    }

    pub(super) fn decode(
        bank: Bank,
        identifier: Digest,
        mut bytes: &[u8],
        geometry: &Geometry<'_>,
    ) -> Result<Self, Error> {
        let pages = geometry.pages.len();
        if bytes.len() != Self::length(geometry.revision, pages) {
            return Err(Error::Invalid);
        }
        let generation = u64::from_le_bytes(take(&mut bytes)?);
        let image = take(&mut bytes)?;
        let request = RequestId {
            invocation: take(&mut bytes)?,
            digest: take(&mut bytes)?,
        };
        let directory = take(&mut bytes)?;
        let unused = pages % 8;
        if unused != 0 && bytes.last().is_some_and(|&b| b >> unused != 0) {
            return Err(Error::Invalid);
        }
        Self::check_request(generation, image, request, geometry.initial.digest)?;
        if generation == 0 && bytes.iter().any(|&byte| byte != 0) {
            return Err(Error::Invalid);
        }
        let selection = Plain(super::copy(bytes)?);
        Ok(Self {
            bank,
            identifier,
            generation,
            image,
            request,
            directory,
            selection,
        })
    }

    pub(super) fn winner(pair: [Option<Self>; 2]) -> Result<Self, Error> {
        match pair {
            [None, None] => Err(Error::Invalid),
            [Some(one), None] | [None, Some(one)] => Ok(one),
            [Some(left), Some(right)] if left.generation == 0 && right.generation == 0 => {
                // Both initial decisions already match the same image pin, zero
                // request and zero bitmap. Whole-bank directories differ.
                if !left.selection.0.is_empty() && left.directory != right.directory {
                    return Err(Error::Invalid);
                }
                Ok(left)
            }
            [Some(left), Some(right)] if left.generation.abs_diff(right.generation) == 1 => {
                Ok(if left.generation > right.generation {
                    left
                } else {
                    right
                })
            }
            _ => Err(Error::Invalid),
        }
    }

    pub(super) fn selected(&self, coordinate: usize) -> Result<Bank, Error> {
        if self.selection.0.is_empty() {
            return Ok(self.bank);
        }
        let mask = self.selection.0.get(coordinate / 8).ok_or(Error::Invalid)?;
        Ok(if mask & (1 << (coordinate % 8)) == 0 {
            Bank::Zero
        } else {
            Bank::One
        })
    }

    pub(super) fn page_generation(&self, generation: u64) -> Result<(), Error> {
        if generation > self.generation
            || (self.selection.0.is_empty() && generation != self.generation)
        {
            return Err(Error::Invalid);
        }
        Ok(())
    }

    pub(super) fn verify(
        &self,
        image: &[u8],
        ids: &[Digest],
        meter: &mut Meter,
    ) -> Result<(), Error> {
        let directory = directory(&self.selection.0, ids, meter)?;
        if directory != self.directory || meter.unit(image)? != self.image {
            return Err(Error::Invalid);
        }
        Ok(())
    }

    pub(super) fn initial(pages: usize) -> Result<Selection, Error> {
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(pages.div_ceil(8))?;
        bytes.resize(pages.div_ceil(8), 0);
        Ok(Selection {
            bytes: Plain(bytes),
            bank: Bank::Zero,
            generation: 0,
            request: RequestId::ZERO,
        })
    }

    pub(super) fn advance(&self, expected: u64, request: RequestId) -> Result<Selection, Error> {
        if self.selection.0.is_empty() {
            return Err(Error::Unsupported);
        }
        if request.invocation == [0; 32] {
            return Err(Error::Invalid);
        }
        if self.request.invocation == request.invocation {
            return Err(if request == self.request {
                Error::RecoveryRequired
            } else {
                Error::Conflict
            });
        }
        if self.generation != expected {
            return Err(Error::Stale);
        }
        Ok(Selection {
            bytes: Plain(super::copy(&self.selection.0)?),
            bank: self.bank.other(),
            generation: self.generation.checked_add(1).ok_or(Error::Overflow)?,
            request,
        })
    }

    pub(super) fn retry(&self, expected: u64, request: RequestId) -> Result<u64, Error> {
        if request.invocation == [0; 32] {
            return Err(Error::Invalid);
        }
        if self.request.invocation != request.invocation {
            return Err(Error::Unproven);
        }
        if self.request.digest != request.digest {
            return Err(Error::Conflict);
        }
        if expected.checked_add(1) != Some(self.generation) {
            return Err(Error::Unproven);
        }
        Ok(self.generation)
    }
}

fn directory(selection: &[u8], ids: &[Digest], meter: &mut Meter) -> Result<Digest, Error> {
    meter.hash(selection.len() as u64 + (ids.len() as u64) * 32)?;
    Ok(crate::v2::rdf::unit_digest_parts([
        selection,
        ids.as_flattened(),
    ]))
}

/// A not-yet-published revision 2 selection.
pub(super) struct Selection {
    bytes: Plain,
    pub(super) bank: Bank,
    pub(super) generation: u64,
    request: RequestId,
}

impl Selection {
    pub(super) fn flip(&mut self, coordinate: usize) -> Result<Bank, Error> {
        let byte = self.bytes.0.get_mut(coordinate / 8).ok_or(Error::Invalid)?;
        let mask = 1 << (coordinate % 8);
        *byte ^= mask;
        Ok(if *byte & mask == 0 {
            Bank::Zero
        } else {
            Bank::One
        })
    }

    pub(super) fn encode(
        &self,
        image: &[u8],
        ids: &[Digest],
        meter: &mut Meter,
    ) -> Result<Vec<u8>, Error> {
        self.encode_publication(image, ids, None, meter)
    }

    pub(super) fn encode_publication(
        &self,
        image: &[u8],
        ids: &[Digest],
        roots: Option<&mut super::session::Roots>,
        meter: &mut Meter,
    ) -> Result<Vec<u8>, Error> {
        let (image, directory) = if let Some(roots) = roots {
            roots.prepare(self.generation, image, &self.bytes.0, ids, meter)?
        } else {
            (meter.unit(image)?, directory(&self.bytes.0, ids, meter)?)
        };
        let mut out = Vec::new();
        out.try_reserve_exact(PREFIX + self.bytes.0.len())?;
        out.extend(self.generation.to_le_bytes());
        out.extend(image);
        out.extend(self.request.invocation);
        out.extend(self.request.digest);
        out.extend(directory);
        out.extend_from_slice(&self.bytes.0);
        Ok(out)
    }
}
