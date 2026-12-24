// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use super::transport::{REGISTRY, exact_frame};
use super::{SnapshotBounds, SnapshotError, SnapshotRangeInput, SnapshotTraffic};
use crate::v2::fields::{Fields, copy_bytes, push};
use crate::v2::read::blob::{Member, Pack, RecipeDeclaration, UnitDeclaration, read_external};
use crate::v2::{
    FrameField, FrameType, LinkState, PayloadBudget, PayloadCapacity, PayloadState, ReadFailure,
    StoredState, ValueName,
};
use core::{cell::Cell, ops::Range};
use purrdf_lex::allocation::try_boxed;
use std::{borrow::Cow, io};

/// A certified occurrence in one immutable P4 source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotOccurrence {
    /// Start of the complete encoded frame.
    pub start: u64,
    /// Encoded frame length.
    pub encoded: u64,
    /// Complete decoded payload length, including the pack directory where present.
    pub decoded: u64,
    /// Segment in the certified occurrence map.
    pub segment: u64,
    /// In-segment frame ordinal.
    pub position: u64,
    /// Predecessor supplied by the authenticated map.
    pub predecessor: [u8; 32],
    /// P1 frame identifier.
    pub identifier: [u8; 32],
}

/// A loose frame or ordinal in a pack.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotMember {
    /// Physical occurrence admitted as a unit.
    pub frame: SnapshotOccurrence,
    /// Pack member index, or absent for a loose frame.
    pub member: Option<usize>,
}

/// Physical callback for a declared object inside one logical snapshot read.
#[derive(Debug, PartialEq, Eq)]
pub enum ObjectRead {
    /// Frame in the carrier, with the selected pack member when present.
    Carrier(SnapshotMember, bool),
    /// Authorized external object, start, length and exact response status.
    External(ValueName, u64, u64, bool),
}

impl purrdf_hash::error::StructuredError for ObjectRead {
    purrdf_hash::error_visit! {
        Carrier(locator, served) => "gts-carrier-read" {
            "segment" => Unsigned(u128::from(locator.frame.segment)),
            "position" => Unsigned(u128::from(locator.frame.position)),
            "start" => Unsigned(u128::from(locator.frame.start)),
            "length" => ByteCount(u128::from(locator.frame.encoded)),
            "decoded" => ByteCount(u128::from(locator.frame.decoded)),
            "identifier" => Bytes(&locator.frame.identifier),
            "predecessor" => Bytes(&locator.frame.predecessor),
            "member" => Value(locator.member.map_or(purrdf_hash::error::ErrorValue::Absent, |index| purrdf_hash::error::ErrorValue::Unsigned(index as u128))),
            "served" => Boolean(*served)
        },
        External(name, start, length, served) => "gts-external-read" {
            "digest" => Bytes(&name.digest), "extent" => ByteCount(u128::from(name.length)),
            "start" => Unsigned(u128::from(*start)), "length" => ByteCount(u128::from(*length)),
            "served" => Boolean(*served)
        }
    }
}

/// The caller-resolved source of a physical range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotStorage {
    /// The GTS object containing the P4 declaration and internal units.
    Carrier,
    /// The authorized public object identified by the external declaration.
    External(ValueName),
}

#[derive(Debug)]
enum Record {
    Unit {
        blob: bool,
        name: ValueName,
        body: Range<usize>,
        verified: Cell<bool>,
    },
    Recipe {
        blob: bool,
        name: ValueName,
        entries: Vec<RecipeUnit>,
    },
    External(ValueName),
}

#[derive(Debug)]
struct RecipeUnit {
    name: ValueName,
    end: u64,
}

fn index_recipe(
    recipe: RecipeDeclaration<'_>,
    bytes: &[u8],
    offset: usize,
) -> Result<Vec<RecipeUnit>, ReadFailure> {
    recipe.collect_entries(bytes, offset, |(name, _), end| RecipeUnit { name, end })
}
#[derive(Debug)]
struct Held {
    at: SnapshotOccurrence,
    bytes: Vec<u8>,
    records: Vec<Record>,
    packed: bool,
}

impl Held {
    fn record(&self, slot: Option<usize>) -> Result<&Record, SnapshotError> {
        if self.packed != slot.is_some() {
            return Err(SnapshotError::Structure);
        }
        self.records
            .get(slot.unwrap_or(0))
            .ok_or(SnapshotError::Structure)
    }
    fn unit(&self, slot: Option<usize>, expected: ValueName) -> Result<&[u8], SnapshotError> {
        let Record::Unit {
            name,
            body,
            verified,
            ..
        } = self.record(slot)?
        else {
            return Err(SnapshotError::Structure);
        };
        if *name != expected {
            return Err(SnapshotError::Identity);
        }
        let payload = &self.bytes[body.clone()];
        // A decoded pack's P1 hash covers every member, but each P4 unit
        // independently declares its own name.
        if !verified.get() {
            if ValueName::of(payload) != expected {
                return Err(SnapshotError::Identity);
            }
            verified.set(true);
        }
        Ok(payload)
    }
}

impl From<ReadFailure> for SnapshotError {
    fn from(e: ReadFailure) -> Self {
        match try_boxed(e) {
            Ok(e) => Self::TransportContent(e),
            Err(e) => Self::Allocation(e),
        }
    }
}

/// Physical byte mapping for a caller-located P4 declaration.
///
/// The resolver supplies the first verified eligible unit in the named immutable
/// segment. The source map is a certification input, never discovered by scanning.
/// Partial recipe reads verify their selected units. External reads require the
/// caller to bind the authorized immutable representation and its extent. Verify
/// a partial interval's native role, payload pin and path under a trusted
/// publication before relying on it. A whole-object read checks the P4 digest.
#[derive(Debug)]
pub struct DeclaredSnapshot<R, U> {
    read: R,
    units: U,
    carrier_size: u64,
    external_size: Option<u64>,
    declaration: SnapshotMember,
    object: ValueName,
    declared: Option<Held>,
    last: Option<Held>,
}
impl<R, U> DeclaredSnapshot<R, U>
where
    R: FnMut(SnapshotStorage, u64, &mut [u8]) -> io::Result<Option<usize>>,
    U: FnMut(ValueName) -> Option<SnapshotMember>,
{
    /// Bind the physical source, declaration and immutable occurrence resolver.
    pub const fn new(
        object: ValueName,
        declaration: SnapshotMember,
        carrier_size: u64,
        external_size: Option<u64>,
        read: R,
        units: U,
    ) -> Self {
        Self {
            read,
            units,
            carrier_size,
            external_size,
            declaration,
            object,
            declared: None,
            last: None,
        }
    }

    fn load(
        &mut self,
        locator: SnapshotMember,
        limits: SnapshotBounds,
        usage: &mut SnapshotTraffic,
        mut trace: Option<&mut Vec<ObjectRead>>,
    ) -> Result<Held, SnapshotError> {
        let at = locator.frame;
        if at.encoded == 0
            || at
                .start
                .checked_add(at.encoded)
                .is_none_or(|n| n > self.carrier_size)
        {
            return Err(SnapshotError::Extent);
        }
        if at.encoded > limits.per_encoded_frame {
            return Err(SnapshotError::Capacity);
        }
        if let Some(log) = trace.as_deref_mut() {
            log.try_reserve(1)?;
        }
        let preceding = *usage;
        usage.admit(limits, at.decoded)?;
        let mut read = |off, out: &mut [u8]| (self.read)(SnapshotStorage::Carrier, off, out);
        let raw = read.range(at.start, at.encoded, limits, usage);
        if let Some(log) = trace
            && usage.requests > preceding.requests
        {
            log.push(ObjectRead::Carrier(locator, raw.is_ok()));
        }
        if raw.is_err() && usage.requests == preceding.requests {
            *usage = preceding;
        }
        let raw = raw?;
        let frame = exact_frame(&raw)?;
        if frame.read_field(FrameField::DecodedLength).uint()? != at.decoded {
            return Err(SnapshotError::Identity);
        }
        let mut budget = PayloadBudget::new(PayloadCapacity {
            stored_bytes_per_frame: at.encoded,
            decoded_bytes_per_frame: at.decoded,
            decoded_bytes_per_read: at.decoded,
        });
        let checked = frame.check(&at.predecessor, None, REGISTRY, &mut budget)?;
        if let Some(error) = checked.malformed {
            return Err(error.into());
        }
        if checked.link.state != LinkState::Linked
            || checked.link.computed_identifier != Some(at.identifier)
            || checked.payload.stored == Some(StoredState::Mismatch)
        {
            return Err(SnapshotError::Identity);
        }
        let data = match checked.payload.state {
            PayloadState::Verified(data) => data,
            PayloadState::Damaged(e) => return Err(SnapshotError::Damaged(e)),
            PayloadState::Unchecked(e) => return Err(SnapshotError::PayloadRefused(e)),
        };
        let kind = checked.kind.ok_or(SnapshotError::Structure)?;
        let base = match &data {
            Cow::Borrowed(p) => frame.start(FrameField::Identifier) - p.len(),
            Cow::Owned(_) => 0,
        };
        let records = decode(kind, frame.read_field(FrameField::Content), &data, base)?;
        let bytes = match data {
            Cow::Owned(decoded) => decoded,
            Cow::Borrowed(_) => raw,
        };
        Ok(Held {
            at,
            bytes,
            records,
            packed: kind == FrameType::Pack,
        })
    }

    fn slice(
        &mut self,
        decl: &Held,
        start: u64,
        length: u64,
        limits: SnapshotBounds,
        usage: &mut SnapshotTraffic,
        mut trace: Option<&mut Vec<ObjectRead>>,
    ) -> Result<Vec<u8>, SnapshotError> {
        let record = decl.record(self.declaration.member)?;
        let end = start + length;
        match record {
            Record::External(name) if *name == self.object => {
                let size = self.external_size.ok_or(SnapshotError::NoLocation)?;
                if size != name.length {
                    return Err(SnapshotError::Identity);
                }
                let mut read =
                    |off, out: &mut [u8]| (self.read)(SnapshotStorage::External(*name), off, out);
                if let Some(log) = trace.as_deref_mut() {
                    log.try_reserve(1)?;
                }
                let preceding = usage.requests;
                let result = read.range(start, length, limits, usage);
                if let Some(log) = trace
                    && usage.requests > preceding
                {
                    log.push(ObjectRead::External(*name, start, length, result.is_ok()));
                }
                result
            }
            Record::Unit {
                blob: true, name, ..
            } if *name == self.object => {
                let body = decl.unit(self.declaration.member, self.object)?;
                Ok(copy_bytes(&body[start as usize..end as usize])?)
            }
            Record::Recipe {
                blob: true,
                name,
                entries,
            } if *name == self.object => {
                let mut output = Vec::new();
                output.try_reserve_exact(
                    usize::try_from(length).map_err(|_| SnapshotError::Capacity)?,
                )?;
                let first = entries.partition_point(|unit| unit.end <= start);
                for unit in &entries[first..] {
                    let pos = unit.end - unit.name.length;
                    let at = (self.units)(unit.name).ok_or(SnapshotError::MissingUnit)?;
                    if at.frame.segment != decl.at.segment || at.frame.position > decl.at.position {
                        return Err(SnapshotError::MissingUnit);
                    }
                    let held = if at.frame == decl.at {
                        decl
                    } else {
                        if self.last.as_ref().is_none_or(|last| last.at != at.frame) {
                            self.last = None;
                            self.last = Some(self.load(at, limits, usage, trace.as_deref_mut())?);
                        }
                        self.last.as_ref().ok_or(SnapshotError::Structure)?
                    };
                    let bytes = held.unit(at.member, unit.name)?;
                    let part = &bytes
                        [start.saturating_sub(pos) as usize..(end.min(unit.end) - pos) as usize];
                    output.extend_from_slice(part);
                    if unit.end >= end {
                        break;
                    }
                }
                Ok(output)
            }
            _ => Err(SnapshotError::Identity),
        }
    }
}

impl<R, U> SnapshotRangeInput for DeclaredSnapshot<R, U>
where
    R: FnMut(SnapshotStorage, u64, &mut [u8]) -> io::Result<Option<usize>>,
    U: FnMut(ValueName) -> Option<SnapshotMember>,
{
    fn range(
        &mut self,
        start: u64,
        length: u64,
        limits: SnapshotBounds,
        usage: &mut SnapshotTraffic,
    ) -> Result<Vec<u8>, SnapshotError> {
        self.range_recorded(start, length, limits, usage, None)
    }

    fn range_recorded(
        &mut self,
        start: u64,
        length: u64,
        limits: SnapshotBounds,
        usage: &mut SnapshotTraffic,
        mut trace: Option<&mut Vec<ObjectRead>>,
    ) -> Result<Vec<u8>, SnapshotError> {
        let end = start
            .checked_add(length)
            .filter(|&n| n <= self.object.length)
            .ok_or(SnapshotError::Extent)?;
        if length == 0 {
            return Ok(Vec::new());
        }
        if length > limits.range_output {
            return Err(SnapshotError::Capacity);
        }
        let declaration = if let Some(d) = self.declared.take() {
            d
        } else {
            self.load(self.declaration, limits, usage, trace.as_deref_mut())?
        };
        let result = self.slice(&declaration, start, length, limits, usage, trace);
        self.declared = Some(declaration);
        let bytes = result?;
        if bytes.len() as u64 != length
            || (start == 0 && end == self.object.length && ValueName::of(&bytes) != self.object)
        {
            return Err(SnapshotError::Identity);
        }
        Ok(bytes)
    }
}

fn decode(
    kind: FrameType,
    mut content: Fields<'_>,
    data: &[u8],
    base: usize,
) -> Result<Vec<Record>, SnapshotError> {
    let mut records = Vec::new();
    let record = match kind {
        FrameType::Chunk | FrameType::Blob => {
            let decl = UnitDeclaration::read(&mut content, kind == FrameType::Blob, REGISTRY)?;
            Record::Unit {
                blob: decl.is_blob(),
                name: ValueName {
                    digest: decl.digest,
                    length: data.len() as u64,
                },
                body: base..base + data.len(),
                verified: Cell::new(false),
            }
        }
        FrameType::Recipe => {
            let decl = RecipeDeclaration::read(&mut content, true, REGISTRY)?;
            Record::Recipe {
                blob: true,
                name: decl.name,
                entries: index_recipe(decl, data, 0)?,
            }
        }
        FrameType::External => Record::External(read_external(content, REGISTRY)?.0),
        FrameType::Pack => {
            let pack = Pack::from_frame(content, data, REGISTRY)?;
            for member in pack.members_with(index_recipe)? {
                let record = match member {
                    Member::Unit(decl, bytes) => {
                        // Pack::members returns sub-slices of this same payload.
                        let start = base + (bytes.as_ptr() as usize - data.as_ptr() as usize);
                        Record::Unit {
                            blob: decl.is_blob(),
                            name: ValueName {
                                digest: decl.digest,
                                length: bytes.len() as u64,
                            },
                            body: start..start + bytes.len(),
                            verified: Cell::new(false),
                        }
                    }
                    Member::Recipe(decl, entries) => Record::Recipe {
                        blob: decl.is_blob(),
                        name: decl.name,
                        entries,
                    },
                    Member::DamagedUnit(..) => return Err(SnapshotError::Identity),
                };
                push(&mut records, record)?;
            }
            return Ok(records);
        }
        _ => return Err(SnapshotError::Structure),
    };
    push(&mut records, record)?;
    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v2::MalformedReason;

    #[test]
    fn pack_range_admission_reports_the_invalid_content_field() {
        let name = ValueName::of(b"a");
        let mut singleton = vec![0x82, 0x81, 0x83, 1, 0x81, 0x58, 32];
        singleton.extend_from_slice(&name.digest);
        singleton.extend_from_slice(&[1, 0x41, b'a']);
        for (count, length, data, error) in [
            (
                0,
                0,
                [0x82, 0x80, 0x40].as_slice(),
                Some((MalformedReason::OutOfRange, 14)),
            ),
            (
                1,
                0,
                singleton.as_slice(),
                Some((MalformedReason::InconsistentCounts, 15)),
            ),
            (1, 1, singleton.as_slice(), None),
        ] {
            let content = [0x82, count, length];
            let result = decode(FrameType::Pack, Fields::at(&content, 13), data, 0);
            if let Some((reason, offset)) = error {
                assert!(matches!(result, Err(SnapshotError::TransportContent(cause))
                    if matches!(*cause, ReadFailure::Wire(wire) if (wire.reason, wire.offset) == (reason, offset))));
            } else {
                assert!(
                    matches!(result.unwrap().as_slice(), [Record::Unit {name: actual, ..}] if *actual == name)
                );
            }
        }
    }
}
