// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Whole-layout validation and the compiled field-access table.

use core::cmp::Reverse;
use std::collections::BinaryHeap;

use purrdf_hash::Domain;
use purrdf_lex::allocation::{Memory, Resident, StorageError};
use purrdf_xsd::wide::gcd;

use super::spec::{EntrySpec, FieldSpec, KindSpec, LayoutSpec, PlacementSpec, RegionSpec};
use super::{AccessError, LayoutError, Occupant, Pin};

const SCHEMA_DOMAIN: Domain = Domain::new(b"purrdf-model/layout-schema/v1");
const PHYSICAL_DOMAIN: Domain = Domain::new(b"purrdf-model/layout-physical/v1");

/// The compiled value domain of one field element.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Kind {
    /// An unsigned integer.
    Unsigned {
        /// Width in bits.
        bits: u8,
    },
    /// A two's complement signed integer.
    Signed {
        /// Width in bits.
        bits: u8,
    },
    /// An integer count of `10^exponent` units.
    Scaled {
        /// Width in bits.
        bits: u8,
        /// Whether the count is two's complement.
        signed: bool,
        /// The decimal exponent of one count.
        exponent: i8,
    },
    /// One bit.
    Boolean,
    /// A dictionary code.
    Enum {
        /// Width in bits.
        bits: u8,
    },
    /// A fixed byte string.
    Bytes {
        /// Length in bytes.
        length: u32,
    },
    /// A table position.
    Reference {
        /// Width in bits.
        bits: u8,
    },
    /// The presence bit of another field's element.
    Presence,
}

impl Kind {
    /// A stable name for diagnostics.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Unsigned { .. } => "unsigned",
            Self::Signed { .. } => "signed",
            Self::Scaled { .. } => "scaled",
            Self::Boolean => "boolean",
            Self::Enum { .. } => "enum",
            Self::Bytes { .. } => "bytes",
            Self::Reference { .. } => "reference",
            Self::Presence => "presence",
        }
    }

    /// The element width in bits.
    #[must_use]
    pub const fn width(self) -> u64 {
        match self {
            Self::Unsigned { bits }
            | Self::Signed { bits }
            | Self::Scaled { bits, .. }
            | Self::Enum { bits }
            | Self::Reference { bits } => bits as u64,
            Self::Boolean | Self::Presence => 1,
            Self::Bytes { length } => length as u64 * 8,
        }
    }

    const fn tag(self) -> u8 {
        match self {
            Self::Unsigned { .. } => 1,
            Self::Signed { .. } => 2,
            Self::Scaled { .. } => 3,
            Self::Boolean => 4,
            Self::Enum { .. } => 5,
            Self::Bytes { .. } => 6,
            Self::Reference { .. } => 7,
            Self::Presence => 8,
        }
    }
}

/// The schema and layout identities of a compiled declaration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct LayoutPins {
    /// The identity of the logical schema alone.
    pub schema: Pin,
    /// The identity of the schema together with its physical placement.
    pub layout: Pin,
}

/// A field handle bound to the layout that resolved it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FieldRef {
    pub(super) slot: u32,
    pub(super) layout: Pin,
}

/// A record handle bound to the layout that resolved it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordRef {
    pub(super) slot: u32,
    pub(super) layout: Pin,
}

/// The exact bits of one field element.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    /// The first bit, counted from the start of the image.
    pub bit_offset: u64,
    /// The number of bits.
    pub bits: u64,
}

impl Span {
    /// The bytes the span touches.
    #[must_use]
    pub const fn byte_range(self) -> core::ops::Range<u64> {
        let first = self.bit_offset / 8;
        if self.bits == 0 {
            return first..first;
        }
        first..self.bit_offset.saturating_add(self.bits).div_ceil(8)
    }

    /// The bits of image byte `byte` inside the span.
    #[must_use]
    pub fn mask(self, byte: u64) -> u8 {
        let low = byte.saturating_mul(8).max(self.bit_offset);
        let high = byte
            .saturating_add(1)
            .saturating_mul(8)
            .min(self.bit_offset.saturating_add(self.bits));
        if low >= high {
            return 0;
        }
        let (from, to) = (low - byte * 8, high - byte * 8);
        #[allow(clippy::cast_possible_truncation, reason = "at most eight bits")]
        let mask = (((1_u16 << to) - 1) & !((1_u16 << from) - 1)) as u8;
        mask
    }
}

/// The compiled description of one field.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct FieldInfo<'a> {
    /// The field identifier.
    pub id: u32,
    /// The field name.
    pub name: &'a str,
    /// The element domain.
    pub kind: Kind,
    /// The element count; one for a scalar.
    pub count: u64,
    /// Whether the field was declared as an array.
    pub array: bool,
    /// The bit offset of element zero.
    pub bit_offset: u64,
    /// The bit distance between elements.
    pub stride_bits: u64,
    /// Whether elements are stored most significant byte first.
    pub big_endian: bool,
    /// The presence field governing this field, if any.
    pub presence: Option<u32>,
    /// The field a presence map governs.
    pub governs: Option<u32>,
    /// The caller's unit of a scaled field.
    pub unit: Option<&'a str>,
    /// The admitted codes of an enum field, in code order.
    pub entries: &'a [EntrySpec],
    /// The values a reference field addresses, by position.
    pub table: &'a [Vec<u8>],
}

#[derive(Debug)]
pub(super) struct Access {
    pub(super) id: u32,
    name: String,
    pub(super) kind: Kind,
    pub(super) offset: u64,
    pub(super) stride: u64,
    pub(super) width: u32,
    pub(super) count: u64,
    array: bool,
    pub(super) big_endian: bool,
    pub(super) presence: Option<u32>,
    pub(super) governs: Option<u32>,
    pub(super) unit: Option<String>,
    pub(super) vocabulary: u32,
}

#[derive(Debug)]
struct RecordDef {
    id: u32,
    name: String,
    members: Vec<u32>,
}

#[derive(Debug)]
pub(super) struct Dictionary {
    id: u32,
    name: String,
    pub(super) entries: Vec<EntrySpec>,
}

#[derive(Debug)]
pub(super) struct Table {
    id: u32,
    name: String,
    pub(super) values: Vec<Vec<u8>>,
    order: Vec<u32>,
}

/// One arithmetic progression of occupied spans.
#[derive(Clone, Copy, Debug)]
pub(super) struct Run {
    start: u64,
    stride: u64,
    width: u64,
    count: u64,
    occupant: Occupant,
}

/// A validated layout: the immutable descriptor every reader and writer of an
/// image shares.
#[derive(Debug)]
pub struct Layout {
    pub(super) accesses: Vec<Access>,
    records: Vec<RecordDef>,
    pub(super) dictionaries: Vec<Dictionary>,
    pub(super) tables: Vec<Table>,
    pub(super) runs: Vec<Run>,
    size: usize,
    size_bits: u64,
    pins: LayoutPins,
}

fn check_names<'a>(
    space: &'static str,
    items: impl Iterator<Item = (u32, &'a str)>,
) -> Result<(), LayoutError> {
    let mut names = Vec::new();
    for (id, name) in items {
        if name.is_empty() {
            return Err(LayoutError::EmptyName { space, id });
        }
        Resident::push(&mut names, name)?;
    }
    names.sort_unstable();
    if let Some(pair) = names.windows(2).find(|pair| pair[0] == pair[1]) {
        return Err(LayoutError::DuplicateName {
            space,
            name: Memory::new(&mut Resident).string(pair[0])?,
        });
    }
    Ok(())
}

fn check_ids(space: &'static str, ids: impl Iterator<Item = u32>) -> Result<(), LayoutError> {
    let mut previous = None;
    for id in ids {
        if previous == Some(id) {
            return Err(LayoutError::DuplicateId { space, id });
        }
        previous = Some(id);
    }
    Ok(())
}

fn check_bits(field: u32, bits: u8) -> Result<u8, LayoutError> {
    if (1..=64).contains(&bits) {
        Ok(bits)
    } else {
        Err(LayoutError::InvalidWidth {
            field,
            bits: u64::from(bits),
        })
    }
}

/// Whether `value` fits in `bits` unsigned bits.
pub(super) const fn fits(value: u64, bits: u8) -> bool {
    bits >= 64 || value >> bits == 0
}

struct Pinner(purrdf_hash::blake3::Hasher);

impl Pinner {
    fn new(domain: Domain) -> Self {
        let mut pinner = Self(purrdf_hash::blake3::Hasher::new());
        pinner.text(domain.as_bytes());
        pinner
    }

    fn number(&mut self, value: u64) {
        self.0.update(&value.to_le_bytes());
    }

    fn text(&mut self, bytes: &[u8]) {
        purrdf_hash::frame::frame_le_into(&mut self.0, bytes);
    }

    fn finish(&self) -> Pin {
        Pin(*self.0.finalize().as_bytes())
    }
}

impl Layout {
    /// Validate a whole declaration and compile its field-access table.
    ///
    /// Every field, record, dictionary, table and placement is checked before
    /// the descriptor exists: identifiers and names are unique, references
    /// resolve, widths are 1 to 64 bits, strides cover their elements,
    /// byte-aligned representations are aligned, every span fits the image
    /// without integer overflow and no two spans share a bit.
    ///
    /// # Errors
    /// Returns the first [`LayoutError`] found, or a storage refusal.
    pub fn compile(spec: LayoutSpec) -> Result<Self, LayoutError> {
        let LayoutSpec { schema, physical } = spec;
        let size_bits = physical
            .size
            .checked_mul(8)
            .ok_or(LayoutError::ImageTooLarge {
                size: physical.size,
            })?;
        let size = usize::try_from(physical.size).map_err(|_| LayoutError::ImageTooLarge {
            size: physical.size,
        })?;

        let mut fields = schema.fields;
        fields.sort_unstable_by_key(|field| field.id);
        check_ids("field", fields.iter().map(|field| field.id))?;
        check_names(
            "field",
            fields.iter().map(|field| (field.id, field.name.as_str())),
        )?;

        let dictionaries = compile_dictionaries(schema.dictionaries)?;
        let tables = compile_tables(schema.tables)?;

        let mut placements = physical.placements;
        placements.sort_unstable_by_key(|placement| placement.field);
        check_ids(
            "placement",
            placements.iter().map(|placement| placement.field),
        )?;

        let mut accesses = Vec::new();
        Memory::new(&mut Resident).reserve(&mut accesses, fields.len())?;
        let mut placed = placements.iter().peekable();
        for field in fields {
            let placement = match placed.peek() {
                Some(next) if next.field < field.id => {
                    return Err(LayoutError::Unknown {
                        space: "field",
                        holder: next.field,
                        id: next.field,
                    });
                }
                Some(next) if next.field == field.id => placed.next(),
                _ => None,
            };
            let Some(placement) = placement else {
                return Err(LayoutError::Unplaced { field: field.id });
            };
            let access = compile_field(field, placement, &dictionaries, &tables, size_bits)?;
            Resident::push(&mut accesses, access)?;
        }
        if let Some(extra) = placed.next() {
            return Err(LayoutError::Unknown {
                space: "field",
                holder: extra.field,
                id: extra.field,
            });
        }
        link_presence(&mut accesses)?;
        check_initial_values(&accesses, &dictionaries, &tables)?;
        let records = compile_records(schema.records, &accesses)?;

        let mut reserved = Vec::new();
        Memory::new(&mut Resident).reserve(&mut reserved, physical.reserved.len())?;
        for (index, region) in physical.reserved.into_iter().enumerate() {
            Resident::push(&mut reserved, (slot_number(index), region))?;
        }
        reserved.sort_unstable_by_key(|(_, region)| (region.bit_offset, region.bits));
        let runs = compile_runs(&accesses, &reserved, size_bits)?;
        if let Some((first, second, bit)) = first_overlap(&runs)? {
            return Err(LayoutError::Overlap { first, second, bit });
        }

        let schema_pin = pin_schema(&accesses, &records, &dictionaries, &tables);
        let layout_pin = pin_layout(schema_pin, physical.size, &accesses, &reserved);
        Ok(Self {
            accesses,
            records,
            dictionaries,
            tables,
            runs,
            size,
            size_bits,
            pins: LayoutPins {
                schema: schema_pin,
                layout: layout_pin,
            },
        })
    }

    /// Compile a declaration for use by state images and patches.
    ///
    /// # Errors
    /// Return the validation error from [`Self::compile`] or a storage
    /// refusal if the shared owner cannot be allocated.
    pub fn compile_shared(spec: LayoutSpec) -> Result<super::SharedLayout, LayoutError> {
        super::SharedLayout::try_new(Self::compile(spec)?)
            .map_err(|_| LayoutError::Storage(StorageError::AllocationFailed))
    }

    /// Compile a declaration and require the identities a release pinned.
    ///
    /// # Errors
    /// Returns the compilation refusal, or [`LayoutError::PinMismatch`] when
    /// the declaration differs from the pinned schema or layout.
    pub fn compile_pinned(spec: LayoutSpec, pinned: &LayoutPins) -> Result<Self, LayoutError> {
        let layout = Self::compile(spec)?;
        for (space, expected, actual) in [
            ("schema", pinned.schema, layout.pins.schema),
            ("layout", pinned.layout, layout.pins.layout),
        ] {
            if expected != actual {
                return Err(LayoutError::PinMismatch {
                    space,
                    expected,
                    actual,
                });
            }
        }
        Ok(layout)
    }

    /// The schema and layout identities.
    #[must_use]
    pub const fn pins(&self) -> &LayoutPins {
        &self.pins
    }

    /// The image size in bytes.
    #[must_use]
    pub const fn size(&self) -> usize {
        self.size
    }

    /// Resolve a field identifier to a handle bound to this layout.
    ///
    /// # Errors
    /// Returns [`AccessError::Unknown`] for an undeclared identifier.
    pub fn field(&self, id: u32) -> Result<FieldRef, AccessError> {
        let slot = self
            .accesses
            .binary_search_by_key(&id, |access| access.id)
            .map_err(|_| AccessError::Unknown { space: "field", id })?;
        Ok(FieldRef {
            slot: slot_number(slot),
            layout: self.pins.layout,
        })
    }

    /// Resolve a record identifier to a handle bound to this layout.
    ///
    /// # Errors
    /// Returns [`AccessError::Unknown`] for an undeclared identifier.
    pub fn record(&self, id: u32) -> Result<RecordRef, AccessError> {
        let slot = self
            .records
            .binary_search_by_key(&id, |record| record.id)
            .map_err(|_| AccessError::Unknown {
                space: "record",
                id,
            })?;
        Ok(RecordRef {
            slot: slot_number(slot),
            layout: self.pins.layout,
        })
    }

    /// The member fields of a record, in access order.
    ///
    /// # Errors
    /// Returns [`AccessError::StaleLayout`] for a handle of another layout.
    pub fn record_members(
        &self,
        record: RecordRef,
    ) -> Result<impl ExactSizeIterator<Item = FieldRef> + '_, AccessError> {
        let members = self.record_slots(record)?;
        let layout = self.pins.layout;
        Ok(members.iter().map(move |slot| FieldRef {
            slot: *slot,
            layout,
        }))
    }

    /// The compiled description of a field.
    ///
    /// # Errors
    /// Returns [`AccessError::StaleLayout`] for a handle of another layout.
    pub fn describe(&self, field: FieldRef) -> Result<FieldInfo<'_>, AccessError> {
        let access = self.access(field)?;
        let (entries, table): (&[EntrySpec], &[Vec<u8>]) = match access.kind {
            Kind::Enum { .. } => (self.entries(access), &[]),
            Kind::Reference { .. } => (&[], self.table(access)),
            _ => (&[], &[]),
        };
        let id_of = |slot: u32| {
            self.accesses
                .get(slot as usize)
                .map_or(slot, |other| other.id)
        };
        Ok(FieldInfo {
            id: access.id,
            name: &access.name,
            kind: access.kind,
            count: access.count,
            array: access.array,
            bit_offset: access.offset,
            stride_bits: access.stride,
            big_endian: access.big_endian,
            presence: access.presence.map(id_of),
            governs: access.governs.map(id_of),
            unit: access.unit.as_deref(),
            entries,
            table,
        })
    }

    /// Resolve an element to its exact bit span.
    ///
    /// # Errors
    /// Returns [`AccessError::StaleLayout`] for a handle of another layout and
    /// [`AccessError::IndexOutOfRange`] past the field's count.
    pub fn span(&self, field: FieldRef, index: u64) -> Result<Span, AccessError> {
        let access = self.access(field)?;
        Ok(Span {
            bit_offset: access.element(index)?,
            bits: u64::from(access.width),
        })
    }

    /// The position of `value` in a reference field's table.
    ///
    /// # Errors
    /// Returns [`AccessError::StaleLayout`] for a handle of another layout and
    /// [`AccessError::KindMismatch`] for a field that is not a reference.
    pub fn table_position(
        &self,
        field: FieldRef,
        value: &[u8],
    ) -> Result<Option<u64>, AccessError> {
        let access = self.access(field)?;
        let Kind::Reference { .. } = access.kind else {
            return Err(AccessError::KindMismatch {
                field: access.id,
                kind: access.kind.name(),
            });
        };
        let Some(table) = self.tables.get(access.vocabulary as usize) else {
            return Ok(None);
        };
        Ok(table
            .order
            .binary_search_by(|position| {
                table
                    .values
                    .get(*position as usize)
                    .map_or(&[][..], Vec::as_slice)
                    .cmp(value)
            })
            .ok()
            .and_then(|found| table.order.get(found))
            .map(|position| u64::from(*position)))
    }

    /// The admitted entries of an enum field, in code order.
    pub(super) fn entries(&self, access: &Access) -> &[EntrySpec] {
        self.dictionaries
            .get(access.vocabulary as usize)
            .map_or(&[], |dictionary| dictionary.entries.as_slice())
    }

    /// The values a reference field addresses.
    pub(super) fn table(&self, access: &Access) -> &[Vec<u8>] {
        self.tables
            .get(access.vocabulary as usize)
            .map_or(&[], |table| table.values.as_slice())
    }

    pub(super) fn access(&self, field: FieldRef) -> Result<&Access, AccessError> {
        self.check(field.layout)?;
        self.accesses
            .get(field.slot as usize)
            .ok_or(AccessError::Unknown {
                space: "field",
                id: field.slot,
            })
    }

    pub(super) fn record_slots(&self, record: RecordRef) -> Result<&[u32], AccessError> {
        self.check(record.layout)?;
        self.records
            .get(record.slot as usize)
            .map(|record| record.members.as_slice())
            .ok_or(AccessError::Unknown {
                space: "record",
                id: record.slot,
            })
    }

    pub(super) fn record_id(&self, record: RecordRef) -> u32 {
        self.records
            .get(record.slot as usize)
            .map_or(record.slot, |record| record.id)
    }

    pub(super) fn check(&self, layout: Pin) -> Result<(), AccessError> {
        if layout == self.pins.layout {
            Ok(())
        } else {
            Err(AccessError::StaleLayout {
                expected: layout,
                actual: self.pins.layout,
            })
        }
    }

    pub(super) const fn size_bits(&self) -> u64 {
        self.size_bits
    }

    pub(super) fn slot_ref(&self, slot: u32) -> FieldRef {
        FieldRef {
            slot,
            layout: self.pins.layout,
        }
    }
}

impl Access {
    /// The first bit of an element.
    pub(super) fn element(&self, index: u64) -> Result<u64, AccessError> {
        if index >= self.count {
            return Err(AccessError::IndexOutOfRange {
                field: self.id,
                index,
                count: self.count,
            });
        }
        // Compilation proved the last element's span fits the image in u64.
        Ok(self.offset + index * self.stride)
    }

    /// Check a run of `len` elements starting at `start`.
    pub(super) fn run(&self, start: u64, len: usize) -> Result<(), AccessError> {
        let end = u64::try_from(len)
            .ok()
            .and_then(|len| start.checked_add(len));
        match end {
            Some(end) if end <= self.count => Ok(()),
            _ => Err(AccessError::IndexOutOfRange {
                field: self.id,
                index: start.max(self.count),
                count: self.count,
            }),
        }
    }
}

fn slot_number(slot: usize) -> u32 {
    // Field and record identifiers are u32, and each is unique, so a slot
    // index is below 2^32.
    u32::try_from(slot).unwrap_or(u32::MAX)
}

fn compile_dictionaries(
    mut dictionaries: Vec<super::spec::DictionarySpec>,
) -> Result<Vec<Dictionary>, LayoutError> {
    dictionaries.sort_unstable_by_key(|dictionary| dictionary.id);
    check_ids("dictionary", dictionaries.iter().map(|item| item.id))?;
    check_names(
        "dictionary",
        dictionaries
            .iter()
            .map(|item| (item.id, item.name.as_str())),
    )?;
    Memory::new(&mut Resident).try_map(dictionaries, |dictionary, _| {
        let mut entries = dictionary.entries;
        if entries.is_empty() {
            return Err(LayoutError::Dictionary {
                dictionary: dictionary.id,
                reason: "a dictionary admits at least one code",
            });
        }
        entries.sort_unstable_by_key(|entry| entry.code);
        if entries.windows(2).any(|pair| pair[0].code == pair[1].code) {
            return Err(LayoutError::Dictionary {
                dictionary: dictionary.id,
                reason: "codes must be distinct",
            });
        }
        check_names(
            "entry",
            entries
                .iter()
                .map(|entry| (dictionary.id, entry.name.as_str())),
        )?;
        Ok(Dictionary {
            id: dictionary.id,
            name: dictionary.name,
            entries,
        })
    })
}

fn compile_tables(mut tables: Vec<super::spec::TableSpec>) -> Result<Vec<Table>, LayoutError> {
    tables.sort_unstable_by_key(|table| table.id);
    check_ids("table", tables.iter().map(|item| item.id))?;
    check_names(
        "table",
        tables.iter().map(|item| (item.id, item.name.as_str())),
    )?;
    Memory::new(&mut Resident).try_map(tables, |table, memory| {
        let count = u32::try_from(table.values.len()).map_err(|_| LayoutError::Table {
            table: table.id,
            reason: "a table holds at most 2^32 values",
        })?;
        let mut order = memory.collect(0..count)?;
        order.sort_unstable_by(|left, right| {
            table.values[*left as usize].cmp(&table.values[*right as usize])
        });
        if order
            .windows(2)
            .any(|pair| table.values[pair[0] as usize] == table.values[pair[1] as usize])
        {
            return Err(LayoutError::Table {
                table: table.id,
                reason: "values must be distinct",
            });
        }
        Ok(Table {
            id: table.id,
            name: table.name,
            values: table.values,
            order,
        })
    })
}

fn compile_kind(
    field: &FieldSpec,
    dictionaries: &[Dictionary],
    tables: &[Table],
) -> Result<(Kind, u32), LayoutError> {
    let id = field.id;
    let unknown = |space, missing| LayoutError::Unknown {
        space,
        holder: id,
        id: missing,
    };
    Ok(match &field.kind {
        KindSpec::Unsigned { bits } => (
            Kind::Unsigned {
                bits: check_bits(id, *bits)?,
            },
            0,
        ),
        KindSpec::Signed { bits } => (
            Kind::Signed {
                bits: check_bits(id, *bits)?,
            },
            0,
        ),
        KindSpec::Scaled {
            bits,
            signed,
            exponent,
            unit,
        } => {
            if unit.is_empty() {
                return Err(LayoutError::EmptyName { space: "unit", id });
            }
            (
                Kind::Scaled {
                    bits: check_bits(id, *bits)?,
                    signed: *signed,
                    exponent: *exponent,
                },
                0,
            )
        }
        KindSpec::Boolean => (Kind::Boolean, 0),
        KindSpec::Enum { bits, dictionary } => {
            let bits = check_bits(id, *bits)?;
            let position = dictionaries
                .binary_search_by_key(dictionary, |item| item.id)
                .map_err(|_| unknown("dictionary", *dictionary))?;
            let largest = dictionaries[position]
                .entries
                .last()
                .map_or(0, |entry| entry.code);
            if !fits(largest, bits) {
                return Err(LayoutError::Dictionary {
                    dictionary: *dictionary,
                    reason: "a code does not fit the enum field width",
                });
            }
            (Kind::Enum { bits }, slot_number(position))
        }
        KindSpec::Bytes { length } => {
            if *length == 0 {
                return Err(LayoutError::InvalidWidth { field: id, bits: 0 });
            }
            (Kind::Bytes { length: *length }, 0)
        }
        KindSpec::Reference { bits, table } => {
            let bits = check_bits(id, *bits)?;
            let position = tables
                .binary_search_by_key(table, |item| item.id)
                .map_err(|_| unknown("table", *table))?;
            let len = tables[position].values.len() as u64;
            if len > 0 && !fits(len - 1, bits) {
                return Err(LayoutError::Table {
                    table: *table,
                    reason: "a position does not fit the reference field width",
                });
            }
            (Kind::Reference { bits }, slot_number(position))
        }
        KindSpec::Presence { of } => (Kind::Presence, *of),
    })
}

fn compile_field(
    field: FieldSpec,
    placement: &PlacementSpec,
    dictionaries: &[Dictionary],
    tables: &[Table],
    size_bits: u64,
) -> Result<Access, LayoutError> {
    let id = field.id;
    let (kind, vocabulary) = compile_kind(&field, dictionaries, tables)?;
    let width = kind.width();
    let width32 = u32::try_from(width).map_err(|_| LayoutError::InvalidWidth {
        field: id,
        bits: width,
    })?;
    let count = field.count.unwrap_or(1);
    if count == 0 {
        return Err(LayoutError::EmptyArray { field: id });
    }
    let stride = match placement.stride_bits {
        0 => width,
        stride if stride < width => {
            return Err(LayoutError::InvalidStride {
                field: id,
                stride,
                width,
            });
        }
        _ if count == 1 => width,
        stride => stride,
    };
    let aligned = placement.bit_offset % 8 == 0 && (count == 1 || stride % 8 == 0);
    if matches!(kind, Kind::Bytes { .. }) {
        if placement.big_endian {
            return Err(LayoutError::Misaligned {
                field: id,
                reason: "a byte string has no byte order",
            });
        }
        if !aligned {
            return Err(LayoutError::Misaligned {
                field: id,
                reason: "a byte string starts on a byte boundary",
            });
        }
    }
    if placement.big_endian && (width % 8 != 0 || !aligned) {
        return Err(LayoutError::Misaligned {
            field: id,
            reason: "a big-endian field is byte-aligned with a whole number of bytes",
        });
    }
    let occupant = Occupant::Field(id);
    let end = (count - 1)
        .checked_mul(stride)
        .and_then(|last| last.checked_add(placement.bit_offset))
        .and_then(|last| last.checked_add(width))
        .ok_or(LayoutError::Overflow { occupant })?;
    if end > size_bits {
        return Err(LayoutError::OutOfBounds {
            occupant,
            end_bit: end,
            size_bits,
        });
    }
    Ok(Access {
        id,
        name: field.name,
        kind,
        offset: placement.bit_offset,
        stride,
        width: width32,
        count,
        array: field.count.is_some(),
        big_endian: placement.big_endian,
        presence: None,
        governs: None,
        unit: match field.kind {
            KindSpec::Scaled { unit, .. } => Some(unit),
            _ => None,
        },
        vocabulary,
    })
}

fn link_presence(accesses: &mut [Access]) -> Result<(), LayoutError> {
    for slot in 0..accesses.len() {
        if accesses[slot].kind != Kind::Presence {
            continue;
        }
        let (id, of) = (accesses[slot].id, accesses[slot].vocabulary);
        let target = accesses
            .binary_search_by_key(&of, |access| access.id)
            .map_err(|_| LayoutError::Unknown {
                space: "field",
                holder: id,
                id: of,
            })?;
        let reason = if accesses[target].kind == Kind::Presence {
            Some("a presence map governs a value field")
        } else if accesses[target].presence.is_some() {
            Some("a field has at most one presence map")
        } else if accesses[target].count != accesses[slot].count {
            Some("a presence map has one bit per governed element")
        } else {
            None
        };
        if let Some(reason) = reason {
            return Err(LayoutError::Presence { field: id, reason });
        }
        accesses[target].presence = Some(slot_number(slot));
        accesses[slot].governs = Some(slot_number(target));
    }
    Ok(())
}

/// A new image holds every bit zero, so a field that cannot be absent must
/// admit its zero stored value: code zero for an enum, position zero for a
/// reference. A field a presence map governs starts absent and is exempt.
fn check_initial_values(
    accesses: &[Access],
    dictionaries: &[Dictionary],
    tables: &[Table],
) -> Result<(), LayoutError> {
    for access in accesses.iter().filter(|access| access.presence.is_none()) {
        match access.kind {
            Kind::Enum { .. } => {
                let dictionary = &dictionaries[access.vocabulary as usize];
                if dictionary
                    .entries
                    .binary_search_by_key(&0, |entry| entry.code)
                    .is_err()
                {
                    return Err(LayoutError::Dictionary {
                        dictionary: dictionary.id,
                        reason: "a field that cannot be absent needs a dictionary that admits code zero",
                    });
                }
            }
            Kind::Reference { .. } => {
                let table = &tables[access.vocabulary as usize];
                if table.values.is_empty() {
                    return Err(LayoutError::Table {
                        table: table.id,
                        reason: "a field that cannot be absent needs a table with an entry",
                    });
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn compile_records(
    mut records: Vec<super::spec::RecordSpec>,
    accesses: &[Access],
) -> Result<Vec<RecordDef>, LayoutError> {
    records.sort_unstable_by_key(|record| record.id);
    check_ids("record", records.iter().map(|item| item.id))?;
    check_names(
        "record",
        records.iter().map(|item| (item.id, item.name.as_str())),
    )?;
    Memory::new(&mut Resident).try_map(records, |record, memory| {
        let fail = |reason| LayoutError::Record {
            record: record.id,
            reason,
        };
        let members = memory.try_map(&record.members, |member, _| {
            accesses
                .binary_search_by_key(member, |access| access.id)
                .map(slot_number)
                .map_err(|_| LayoutError::Unknown {
                    space: "field",
                    holder: record.id,
                    id: *member,
                })
        })?;
        let Some(first) = members.first() else {
            return Err(fail("a record has at least one member"));
        };
        let count = accesses[*first as usize].count;
        for slot in &members {
            let access = &accesses[*slot as usize];
            if access.kind == Kind::Presence {
                return Err(fail("presence maps change through their governed field"));
            }
            if access.count != count {
                return Err(fail("members share one element count"));
            }
        }
        // Duplicates are found in one pass over a sorted admitted copy, so the
        // check costs n log n rather than a rescan of every prefix. The members
        // keep their declared order for reads, writes and the pin.
        let mut sorted = Vec::new();
        memory.reserve(&mut sorted, members.len())?;
        sorted.extend_from_slice(&members);
        sorted.sort_unstable();
        if sorted.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(fail("members are distinct"));
        }
        Ok(RecordDef {
            id: record.id,
            name: record.name,
            members,
        })
    })
}

/// The most candidate start differences one pair of interleaved arrays may
/// need. A pair that needs more is refused, because a host that compiles an
/// untrusted declaration must not spend unbounded time on it.
const CANDIDATE_LIMIT: u64 = 1 << 22;

/// Why a pair of progressions could not be decided.
enum Undecided {
    /// The pair needs this many candidate differences, above the limit.
    Costly(u64),
}

/// The first bit that two occupants share, reported with the occupant that
/// starts earlier first, or `None` when no bit is shared.
///
/// Every pair of runs is compared, and each pair is decided by arithmetic on
/// its element indices rather than by visiting elements. A pair whose
/// bounding intervals are disjoint is skipped. A pair of progressions is
/// checked for each start difference that makes two elements meet and that
/// the gcd of the strides allows, at most [`CANDIDATE_LIMIT`] of them, and
/// each candidate is solved as a linear congruence. A pair that needs more
/// candidates is decided element by element when its shorter array has at most
/// that many elements. A single-element run against a progression is a window
/// test.
///
/// # Errors
///
/// [`LayoutError::OverlapCheckTooCostly`] when a pair of progressions needs
/// more candidate differences than the limit and neither array is short enough
/// to walk.
fn first_overlap(runs: &[Run]) -> Result<Option<(Occupant, Occupant, u64)>, LayoutError> {
    let mut best: Option<(Occupant, Occupant, u64)> = None;
    for (index, a) in runs.iter().enumerate() {
        for b in &runs[index + 1..] {
            if !bounds_meet(a, b) {
                continue;
            }
            let (first, second) = if a.start <= b.start {
                (a.occupant, b.occupant)
            } else {
                (b.occupant, a.occupant)
            };
            let bit = match first_shared_bit(a, b) {
                Ok(Some(bit)) => bit,
                Ok(None) => continue,
                Err(Undecided::Costly(candidates)) => {
                    return Err(LayoutError::OverlapCheckTooCostly {
                        first,
                        second,
                        candidates,
                        limit: CANDIDATE_LIMIT,
                    });
                }
            };
            if best.is_none_or(|(_, _, current)| bit < current) {
                best = Some((first, second, bit));
            }
        }
    }
    Ok(best)
}

/// Whether the bounding intervals of two runs meet.
fn bounds_meet(a: &Run, b: &Run) -> bool {
    let end = |run: &Run| run.start + (run.count - 1) * run.stride + run.width;
    a.start < end(b) && b.start < end(a)
}

/// The first shared bit of two runs, or `None`. Element `i` of a run covers
/// `[start + i*stride, start + i*stride + width)`. A run of one element has
/// index zero only, so its stride is immaterial and is taken as one.
fn first_shared_bit(a: &Run, b: &Run) -> Result<Option<u64>, Undecided> {
    let (ca, cb) = (i128::from(a.count), i128::from(b.count));
    let (sa, sb) = (i128::from(a.start), i128::from(b.start));
    let (wa, wb) = (i128::from(a.width), i128::from(b.width));
    let da = if ca == 1 { 1 } else { i128::from(a.stride) };
    let db = if cb == 1 { 1 } else { i128::from(b.stride) };
    let bit = match (ca, cb) {
        (1, 1) => (sa < sb + wb && sb < sa + wa).then(|| sa.max(sb)),
        (1, _) => single_against_run(sa, wa, sb, wb, db, cb),
        (_, 1) => single_against_run(sb, wb, sa, wa, da, ca),
        _ => progressions_share(sa, da, wa, ca, sb, db, wb, cb)?,
    };
    Ok(bit.map(|bit| u64::try_from(bit).unwrap_or(u64::MAX)))
}

/// The first shared bit of one interval `[x0, x0 + wx)` and a progression
/// whose element `j` covers `[y0 + j*dy, y0 + j*dy + wy)`, for `j < cy`.
fn single_against_run(x0: i128, wx: i128, y0: i128, wy: i128, dy: i128, cy: i128) -> Option<i128> {
    // An element meets the interval exactly when its start lies in
    // `[x0 - wy + 1, x0 + wx - 1]`. Starts rise with `j`, so the first
    // element that meets it gives the first shared bit.
    let (lo, hi) = (x0 - wy + 1, x0 + wx - 1);
    let j = ceil_div(lo - y0, dy).max(0);
    let start = y0 + j * dy;
    (j < cy && start <= hi).then(|| x0.max(start))
}

/// The first shared bit of two progressions, or `None`.
///
/// Elements `x = sa + i*da` and `y = sb + j*db` meet exactly when
/// `x - y` lies in `[-(wa - 1), wb - 1]`. For each such difference `t`,
/// `i*da - j*db = t - (sa - sb)` is solved over the boxes of indices. The
/// solutions form a progression in `k`, and both elements rise with `k`, so
/// the least feasible `k` gives the first shared bit for that difference.
///
/// The equation has a solution only when the gcd `g` of the strides divides
/// `t - (sa - sb)`, so only those `t` are visited, `g` apart. The strides and
/// every span end are below `2^64` bits, so the residues `m` and `n` and the
/// inverse are below `2^64` and their product is formed in `u128`. An index
/// `i0` of `ca` or more has no solution and is skipped before it is
/// multiplied, so `i0 * da` stays below `2^64`.
///
/// When the candidate count is over the limit but the shorter array has no
/// more elements than the limit, the pair is decided element by element
/// instead: each element of the shorter array is tested against the other
/// array's progression, and the first shared bit is the least found. Only a
/// pair over the limit on both routes is refused.
#[allow(
    clippy::too_many_arguments,
    reason = "two progressions of four parameters each"
)]
fn progressions_share(
    sa: i128,
    da: i128,
    wa: i128,
    ca: i128,
    sb: i128,
    db: i128,
    wb: i128,
    cb: i128,
) -> Result<Option<i128>, Undecided> {
    let offset = sa - sb;
    // Both strides are positive: a progression of two or more elements has a
    // stride of at least its width.
    let g = i128::try_from(gcd(
        u128::try_from(da).unwrap_or(1),
        u128::try_from(db).unwrap_or(1),
    ))
    .unwrap_or(1);
    let (m, n) = (db / g, da / g);
    let (low, high) = (-(wa - 1), wb - 1);
    let first = low + (offset - low).rem_euclid(g);
    if first > high {
        return Ok(None);
    }
    let candidates = u64::try_from((high - first) / g + 1).unwrap_or(u64::MAX);
    if candidates > CANDIDATE_LIMIT {
        // The shorter progression has few elements when its array is short,
        // and each of them is decided exactly against the other run.
        let shorter = u64::try_from(ca.min(cb)).unwrap_or(u64::MAX);
        if shorter > CANDIDATE_LIMIT {
            return Err(Undecided::Costly(candidates.min(shorter)));
        }
        let (few, many) = if ca <= cb {
            ((sa, da, wa, ca), (sb, db, wb, cb))
        } else {
            ((sb, db, wb, cb), (sa, da, wa, ca))
        };
        return Ok((0..few.3)
            .filter_map(|i| {
                single_against_run(few.0 + i * few.1, few.2, many.0, many.2, many.1, many.3)
            })
            .min());
    }
    // The inverse of `n` modulo `m` is the same for every candidate.
    let inverse = if m == 1 {
        0
    } else {
        modinv(n.rem_euclid(m), m)
    };
    let mut best: Option<i128> = None;
    let mut t = first;
    while t <= high {
        let r = t - offset;
        t += g;
        // i*n ≡ r/g (mod m) fixes i modulo m; j follows from the equation.
        let i0 = if m == 1 {
            0
        } else {
            let residue = u128::try_from((r / g).rem_euclid(m)).unwrap_or(0);
            let product = residue * u128::try_from(inverse).unwrap_or(0);
            i128::try_from(product % u128::try_from(m).unwrap_or(1)).unwrap_or(0)
        };
        if i0 >= ca {
            continue;
        }
        let j0 = (i0 * da - r) / db;
        let k_lo = ceil_div(-i0, m).max(ceil_div(-j0, n));
        let k_hi = floor_div(ca - 1 - i0, m).min(floor_div(cb - 1 - j0, n));
        if k_lo > k_hi {
            continue;
        }
        let (i, j) = (i0 + k_lo * m, j0 + k_lo * n);
        let bit = (sa + i * da).max(sb + j * db);
        best = Some(best.map_or(bit, |current| current.min(bit)));
    }
    Ok(best)
}

/// The inverse of `a` modulo `m`, for `a` and `m` coprime and `m > 1`.
fn modinv(a: i128, m: i128) -> i128 {
    let (mut old_r, mut r) = (a, m);
    let (mut old_s, mut s) = (1_i128, 0_i128);
    while r != 0 {
        let q = old_r / r;
        (old_r, r) = (r, old_r - q * r);
        (old_s, s) = (s, old_s - q * s);
    }
    old_s.rem_euclid(m)
}

fn floor_div(a: i128, b: i128) -> i128 {
    a.div_euclid(b)
}

fn ceil_div(a: i128, b: i128) -> i128 {
    -((-a).div_euclid(b))
}

fn compile_runs(
    accesses: &[Access],
    reserved: &[(u32, RegionSpec)],
    size_bits: u64,
) -> Result<Vec<Run>, LayoutError> {
    let mut runs = Vec::new();
    Memory::new(&mut Resident).reserve(&mut runs, accesses.len() + reserved.len())?;
    for access in accesses {
        let width = u64::from(access.width);
        // Elements that abut form one interval, so a dense array is one run
        // however many elements it holds. Field compilation has already
        // checked that the whole array ends inside the image, so the product
        // cannot overflow.
        let run = if access.count > 1 && access.stride == width {
            Run {
                start: access.offset,
                stride: width * access.count,
                width: width * access.count,
                count: 1,
                occupant: Occupant::Field(access.id),
            }
        } else {
            Run {
                start: access.offset,
                stride: access.stride,
                width,
                count: access.count,
                occupant: Occupant::Field(access.id),
            }
        };
        Resident::push(&mut runs, run)?;
    }
    for (index, region) in reserved {
        let occupant = Occupant::Reserved(*index);
        if region.bits == 0 {
            return Err(LayoutError::EmptyRegion { region: *index });
        }
        let end = region
            .bit_offset
            .checked_add(region.bits)
            .ok_or(LayoutError::Overflow { occupant })?;
        if end > size_bits {
            return Err(LayoutError::OutOfBounds {
                occupant,
                end_bit: end,
                size_bits,
            });
        }
        Resident::push(
            &mut runs,
            Run {
                start: region.bit_offset,
                stride: region.bits,
                width: region.bits,
                count: 1,
                occupant,
            },
        )?;
    }
    Ok(runs)
}

/// Visit every occupied span in bit order, with the end and occupant of the
/// span before it.
///
/// The visit is a merge of the arithmetic progressions, so it holds one
/// cursor per run rather than one entry per element.
pub(super) fn for_each_span<E: From<StorageError>>(
    runs: &[Run],
    mut visit: impl FnMut(u64, u64, Occupant, Option<(u64, Occupant)>) -> Result<(), E>,
) -> Result<(), E> {
    let mut cursors = Vec::new();
    Memory::new(&mut Resident).reserve(&mut cursors, runs.len())?;
    for (index, run) in runs.iter().enumerate() {
        cursors.push(Reverse((run.start, index, 0_u64)));
    }
    let mut heap = BinaryHeap::from(cursors);
    let mut covered: Option<(u64, Occupant)> = None;
    while let Some(Reverse((start, index, element))) = heap.pop() {
        let Some(run) = runs.get(index) else {
            continue;
        };
        // Compilation checked that every element of a run ends inside the
        // image before any run is visited.
        let end = start + run.width;
        visit(start, end, run.occupant, covered)?;
        if covered.is_none_or(|(covered_end, _)| end > covered_end) {
            covered = Some((end, run.occupant));
        }
        if element + 1 < run.count {
            heap.push(Reverse((start + run.stride, index, element + 1)));
        }
    }
    Ok(())
}

fn pin_schema(
    accesses: &[Access],
    records: &[RecordDef],
    dictionaries: &[Dictionary],
    tables: &[Table],
) -> Pin {
    let mut pinner = Pinner::new(SCHEMA_DOMAIN);
    pinner.number(accesses.len() as u64);
    for access in accesses {
        pinner.number(u64::from(access.id));
        pinner.text(access.name.as_bytes());
        pinner.number(u64::from(access.kind.tag()));
        let (bits, signed, exponent) = match access.kind {
            Kind::Scaled {
                bits,
                signed,
                exponent,
            } => (u64::from(bits), u64::from(signed), i64::from(exponent)),
            other => (other.width(), 0, 0),
        };
        pinner.number(bits);
        pinner.number(signed);
        pinner.number(exponent.cast_unsigned());
        pinner.text(access.unit.as_deref().unwrap_or_default().as_bytes());
        let vocabulary = match access.kind {
            Kind::Enum { .. } => u64::from(dictionaries[access.vocabulary as usize].id),
            Kind::Reference { .. } => u64::from(tables[access.vocabulary as usize].id),
            Kind::Presence => u64::from(access.vocabulary),
            _ => 0,
        };
        pinner.number(vocabulary);
        pinner.number(if access.array { access.count } else { 0 });
    }
    pinner.number(records.len() as u64);
    for record in records {
        pinner.number(u64::from(record.id));
        pinner.text(record.name.as_bytes());
        pinner.number(record.members.len() as u64);
        for member in &record.members {
            pinner.number(u64::from(accesses[*member as usize].id));
        }
    }
    pinner.number(dictionaries.len() as u64);
    for dictionary in dictionaries {
        pinner.number(u64::from(dictionary.id));
        pinner.text(dictionary.name.as_bytes());
        pinner.number(dictionary.entries.len() as u64);
        for entry in &dictionary.entries {
            pinner.number(entry.code);
            pinner.text(entry.name.as_bytes());
        }
    }
    pinner.number(tables.len() as u64);
    for table in tables {
        pinner.number(u64::from(table.id));
        pinner.text(table.name.as_bytes());
        pinner.number(table.values.len() as u64);
        for value in &table.values {
            pinner.text(value);
        }
    }
    pinner.finish()
}

fn pin_layout(schema: Pin, size: u64, accesses: &[Access], reserved: &[(u32, RegionSpec)]) -> Pin {
    let mut pinner = Pinner::new(PHYSICAL_DOMAIN);
    pinner.text(schema.as_bytes());
    pinner.number(size);
    for access in accesses {
        pinner.number(u64::from(access.id));
        pinner.number(access.offset);
        pinner.number(access.stride);
        pinner.number(u64::from(access.big_endian));
    }
    pinner.number(reserved.len() as u64);
    for (_, region) in reserved {
        pinner.number(region.bit_offset);
        pinner.number(region.bits);
    }
    pinner.finish()
}
