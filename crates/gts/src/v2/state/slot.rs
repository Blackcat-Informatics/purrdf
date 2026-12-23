// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Exact immutable working-slot boundaries. Only the contents of three byte
//! strings can change. Never use a resync scan, a link witness or a cached
//! content decision to locate a writable range.

use super::{Bank, Digest, Error, Geometry, Meter, Resource};
use crate::v2::{
    FrameField as Field, FrameType, Item, Range,
    fields::{Fields, write_uint},
    link::frame_hasher,
    payload::payload_digest,
    references::write_blob_name,
    snapshot::transport::HEADER,
    writer::{Buffer, snapshot_commit},
};
use purrdf_lex::cbor::head;
use std::io;

// A frame's fixed fields, content and heads fit in 256 bytes, including
// the terminal commit. Private payloads add at most 255 padding bytes
// and 80 bytes of protection. The selected directory bounds both revisions.
const ENVELOPE: usize = 256;

pub(super) fn maximum(
    prefix: usize,
    definition: &super::definition::Definition,
) -> Result<u64, Error> {
    let count = definition.pages.len();
    let directory = super::decision::Decision::length(super::Revision::Selected, count);
    let protection = if definition.key.is_some() {
        255 + 80
    } else {
        0
    };
    // At most 4096 pages of 65536 bytes each fit in one admitted bank.
    let bank = definition.initial.length
        + (8 * count + directory + (count + 1) * (ENVELOPE + protection)) as u64;
    (prefix as u64)
        .checked_add((HEADER.len() + ENVELOPE) as u64 + 2 * bank)
        .ok_or(Error::Overflow)
}

// One opener leaf (35), one peak in the range root (37) and the
// seven-field identity of the plain empty count-zero commit (109).
pub(super) fn charge_terminal(meter: &mut Meter) -> Result<(), Error> {
    for length in [35, 37, 0, 109] {
        meter.hash(length)?;
    }
    Ok(())
}

fn frame_at(input: &[u8], maximum: usize) -> Result<Item<'_>, Error> {
    let bytes = &input[..input.len().min(maximum)];
    let item = Item::first_with_depth(bytes, crate::v2::NESTING_LIMIT)
        .map_err(|err| match err.kind() {
            purrdf_lex::cbor::DecodeErrorKind::Truncated if bytes.len() < maximum => {
                Error::Incomplete
            }
            _ => Error::Invalid,
        })?
        .ok_or(Error::Incomplete)?;
    item.validate_grammar()?;
    Ok(item)
}

pub(super) fn revision(input: &[u8], prefix: usize) -> Result<super::Revision, Error> {
    let tail = input.get(prefix..).ok_or(Error::Incomplete)?;
    let (header, rest) = tail
        .split_at_checked(HEADER.len())
        .ok_or(Error::Incomplete)?;
    if header != HEADER {
        return Err(Error::Invalid);
    }
    let item = frame_at(rest, 65872 + ENVELOPE)?;
    let frame = item
        .frame()
        .map_err(|_| Error::Invalid)?
        .ok_or(Error::Invalid)?;
    if frame.field(Field::FrameType) != [FrameType::StatePage as u8] {
        return Err(Error::Invalid);
    }
    let mut fields = frame.read_field(Field::Content);
    fields.record(6)?;
    match fields.uint()? {
        1 => Ok(super::Revision::WholeBank),
        2 => Ok(super::Revision::Selected),
        _ => Err(Error::Unsupported),
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Address {
    pub(super) bank: Bank,
    pub(super) coordinate: usize,
    pub(super) length: usize,
    pub(super) decision: bool,
}

impl Address {
    pub(super) fn new(
        geometry: &Geometry<'_>,
        bank: Bank,
        coordinate: usize,
    ) -> Result<Self, Error> {
        let logical = if let Some(&length) = geometry.pages.get(coordinate) {
            usize::try_from(length)
                .map_err(|_| Error::Overflow)?
                .checked_add(8)
                .ok_or(Error::Overflow)?
        } else if coordinate == geometry.pages.len() {
            super::decision::Decision::length(geometry.revision, coordinate)
        } else {
            return Err(Error::Invalid);
        };
        let length = if geometry.key.is_some() {
            logical.next_multiple_of(256) + 80
        } else {
            logical
        };
        Ok(Self {
            bank,
            coordinate,
            length,
            decision: coordinate == geometry.pages.len(),
        })
    }

    pub(super) fn content(
        self,
        geometry: &Geometry<'_>,
        sink: &mut impl io::Write,
    ) -> io::Result<()> {
        head::write_head(sink, head::ARRAY, 6)?;
        write_uint(sink, geometry.revision as u64)?;
        head::write_bytes(sink, &geometry.release)?;
        head::write_head(sink, head::ARRAY, 2)?;
        write_blob_name(sink, &geometry.definition.digest)?;
        write_uint(sink, geometry.definition.length)?;
        write_uint(sink, self.bank as u64)?;
        write_uint(sink, self.coordinate as u64)?;
        write_uint(sink, self.length as u64)
    }
}

#[derive(Debug)]
pub(super) struct Slot {
    pub(super) address: Address,
    pub(super) start: usize,
    pub(super) digest: usize,
    pub(super) payload: usize,
    pub(super) identifier: usize,
    pub(super) end: usize,
    identity_start: usize,
    content_start: usize,
    content_end: usize,
}

impl Slot {
    pub(super) fn identity_length(&self) -> u64 {
        35 + (self.digest - self.identity_start) as u64 + 32
    }

    pub(super) fn frame_length(&self) -> usize {
        self.end - self.start
    }
    pub(super) fn parse(
        input: &[u8],
        start: usize,
        geometry: &Geometry<'_>,
        address: Address,
    ) -> Result<Self, Error> {
        let remaining = input.get(start..).ok_or(Error::Incomplete)?;
        // The maximum header, the 6-field content and all fixed envelope fields
        // fit within 256 bytes. Delimit no farther than the admitted slot.
        let item = frame_at(remaining, address.length + ENVELOPE)?;
        let frame = item
            .frame()
            .map_err(|_| Error::Invalid)?
            .ok_or(Error::Invalid)?;
        let content = frame.field(Field::Content);
        let mut expected = Buffer::default();
        address.content(geometry, &mut expected)?;
        if frame.field(Field::FrameType) != [FrameType::StatePage as u8]
            || frame.field(Field::Critical) != [0xf4]
            || frame.field(Field::Transparent) != [0xf5]
            || content != expected.into_inner()
            || frame.field(Field::Storage) != [0x81, 1]
            || frame.field(Field::Signatures) != [0x80]
        {
            return Err(Error::Invalid);
        }
        let mut length = Fields::new(frame.field(Field::DecodedLength));
        if length.uint()? != address.length as u64 {
            return Err(Error::Invalid);
        }
        length.finish()?;
        let bytes = |field, size| -> Result<usize, Error> {
            let wire = frame.field(field);
            let mut values = Fields::new(wire);
            if values.bytes()?.len() != size {
                return Err(Error::Invalid);
            }
            values.finish()?;
            Ok(start + frame.start(field) + wire.len() - size)
        };
        Ok(Self {
            address,
            start,
            end: start + item.bytes().len(),
            digest: bytes(Field::PayloadDigest, 32)?,
            payload: bytes(Field::Payload, address.length)?,
            identifier: bytes(Field::Identifier, 32)?,
            identity_start: start + frame.start(Field::FrameType),
            content_start: start + frame.start(Field::Content),
            content_end: start + frame.start(Field::DecodedLength),
        })
    }

    pub(super) fn content<'a>(&self, input: &'a [u8]) -> Result<&'a [u8], Error> {
        input
            .get(self.content_start..self.content_end)
            .ok_or(Error::Incomplete)
    }

    pub(super) fn prepare<'a>(
        &self,
        input: &[u8],
        stored: &'a [u8],
        opener: &Digest,
        meter: &mut Meter,
    ) -> Result<Parts<'a>, Error> {
        if stored.len() != self.address.length {
            return Err(Error::Invalid);
        }
        let prefix = input
            .get(self.identity_start..self.digest)
            .ok_or(Error::Incomplete)?;
        meter.hash(stored.len() as u64)?;
        let digest = payload_digest(stored);
        meter.hash(self.identity_length())?;
        let mut hash = frame_hasher::<1024>(opener);
        hash.update(prefix);
        hash.update(&digest);
        let identifier = *hash.finalize().as_bytes();
        Ok(Parts {
            stored,
            digest,
            identifier,
        })
    }

    pub(super) fn verify<'a>(
        &self,
        input: &'a [u8],
        opener: &Digest,
        meter: &mut Meter,
    ) -> Result<Option<Parts<'a>>, Error> {
        let stored = input
            .get(self.payload..self.payload + self.address.length)
            .ok_or(Error::Incomplete)?;
        let parts = self.prepare(input, stored, opener, meter)?;
        let valid = parts
            .ranges(self)
            .into_iter()
            .all(|(start, data)| input.get(start..start + data.len()) == Some(data));
        Ok(valid.then_some(parts))
    }
}

pub(super) struct Parts<'a> {
    pub(super) stored: &'a [u8],
    pub(super) digest: Digest,
    pub(super) identifier: Digest,
}

impl Parts<'_> {
    pub(super) fn ranges(&self, slot: &Slot) -> [(usize, &[u8]); 3] {
        [
            (slot.payload, self.stored),
            (slot.digest, &self.digest),
            (slot.identifier, &self.identifier),
        ]
    }
}

#[derive(Debug)]
pub(super) struct Extents {
    pub(super) opener: Digest,
    slots: Vec<Slot>,
    stride: usize,
    pub(super) reserved: u64,
}

impl Extents {
    pub(super) fn check_positions(
        &self,
        positions: &[crate::v2::FramePosition],
    ) -> Result<(), Error> {
        let (commit, slots) = positions.split_last().ok_or(Error::Invalid)?;
        if slots.len() != self.slots.len()
            || commit.frame_type != FrameType::Commit
            || self
                .slots
                .last()
                .is_none_or(|slot| slot.end as u64 != commit.offset)
            || self.slots.iter().zip(slots).any(|(slot, reported)| {
                reported.frame_type != FrameType::StatePage
                    || reported.offset != slot.start as u64
                    || reported.length != (slot.end - slot.start) as u64
            })
        {
            return Err(Error::Invalid);
        }
        Ok(())
    }

    pub(super) fn walk(
        input: &[u8],
        prefix: usize,
        geometry: &Geometry<'_>,
        meter: &mut Meter,
    ) -> Result<Self, Error> {
        let mut at = prefix.checked_add(HEADER.len()).ok_or(Error::Overflow)?;
        if input.get(prefix..at).ok_or(Error::Incomplete)? != HEADER {
            return Err(Error::Invalid);
        }
        meter.hash(HEADER.len() as u64)?;
        let opener = crate::v2::snapshot::opener();
        let stride = geometry.pages.len() + 1;
        let mut slots = Vec::new();
        slots.try_reserve_exact(2 * stride)?;
        let mut reserved = 0;
        for bank in [Bank::Zero, Bank::One] {
            for coordinate in 0..stride {
                meter.debit(Resource::Work, 1)?;
                let address = Address::new(geometry, bank, coordinate)?;
                let slot = Slot::parse(input, at, geometry, address)?;
                reserved += address.length as u64 + 64;
                at = slot.end;
                slots.push(slot);
            }
        }
        charge_terminal(meter)?;
        let mut terminal = Buffer::default();
        snapshot_commit(&mut terminal, &opener, &Range::new(&opener))?;
        let expected = terminal.into_inner();
        let tail = input.get(at..).ok_or(Error::Incomplete)?;
        if tail.len() < expected.len() {
            return Err(Error::Incomplete);
        }
        if tail != expected {
            return Err(Error::Invalid);
        }
        Ok(Self {
            opener,
            slots,
            stride,
            reserved,
        })
    }

    pub(super) fn get(&self, bank: Bank, coordinate: usize) -> Result<&Slot, Error> {
        if coordinate >= self.stride {
            return Err(Error::Invalid);
        }
        self.slots
            .get(bank as usize * self.stride + coordinate)
            .ok_or(Error::Incomplete)
    }
}
