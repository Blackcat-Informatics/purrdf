// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P12 field domains over the model's compiled bit spans. The private
//! table uses dense handles. Release identities and wire IDs stay intact.

pub(super) mod mapping;

use super::{
    Digest, Error, Meter, Resource, ValueName,
    definition::{Assets, pin},
};
use crate::v2::{fields::Fields, working::label};
use purrdf_model::layout::{
    AccessError, Epoch, FieldRef, FieldSpec, InstanceId, KindSpec, Layout, LayoutSpec,
    PhysicalSpec, PlacementSpec, SchemaSpec, SharedLayout, StateImage, Value,
};

#[derive(Debug)]
enum Domain {
    Signed(i64, i64),
    Unsigned(u64, u64),
    Codes(Vec<u64>),
    Bytes,
    Object,
}

#[derive(Debug)]
struct Column {
    wire: u64,
    unit: Vec<u8>,
    dictionary: Option<ValueName>,
    count: u64,
    domain: Domain,
    size: usize,
    handle: FieldRef,
}

#[derive(Debug)]
pub(super) struct Table {
    layout: SharedLayout,
    columns: Vec<Column>,
    occurrences: u64,
}

fn dictionary(data: &[u8], lo: u64, hi: u64, meter: &mut Meter) -> Result<Domain, Error> {
    let mut fields = Fields::new(data);
    let count = fields.array()?;
    if count == 0 || count > data.len() as u64 {
        return Err(Error::Invalid);
    }
    meter.debit(Resource::Work, count)?;
    let mut codes = Vec::new();
    codes.try_reserve_exact(count as usize)?;
    let mut labels = crate::FastSet::default();
    labels.try_reserve(count as usize)?;
    for _ in 0..count {
        fields.record(2)?;
        let code = fields.uint()?;
        let text = label(&mut fields)?;
        if code < lo
            || code > hi
            || codes.last().is_some_and(|&prev| prev >= code)
            || !labels.insert(text)
        {
            return Err(Error::Invalid);
        }
        codes.push(code);
    }
    fields.finish()?;
    Ok(Domain::Codes(codes))
}

struct Description<'a> {
    wire: u64,
    unit: &'a str,
    kind: &'a str,
    count: u64,
    min: Option<&'a [u8; 8]>,
    max: Option<&'a [u8; 8]>,
    dictionary: Option<ValueName>,
}

impl<'a> Description<'a> {
    fn read(fields: &mut Fields<'a>, previous: u64) -> Result<Self, Error> {
        fields.record(8)?;
        let wire = fields.uint()?;
        if wire <= previous {
            return Err(Error::Invalid);
        }
        label(fields)?;
        let unit = label(fields)?;
        let kind = label(fields)?;
        let count = fields.uint()?;
        if count == 0 {
            return Err(Error::Invalid);
        }
        let min = fields.option(Fields::fixed_bytes)?;
        let max = fields.option(Fields::fixed_bytes)?;
        let dictionary = fields.option(pin)?;
        Ok(Self {
            wire,
            unit,
            kind,
            count,
            min,
            max,
            dictionary,
        })
    }

    fn lower(
        &self,
        width: u64,
        assets: &Assets<'_>,
        meter: &mut Meter,
    ) -> Result<(KindSpec, Domain), Error> {
        if (self.kind == "enum") != self.dictionary.is_some() {
            return Err(Error::Invalid);
        }
        if matches!(self.kind, "bytes" | "object") {
            if self.min.is_some()
                || self.max.is_some()
                || width % 8 != 0
                || width > 65536 * 8
                || (self.kind == "object" && width != 256)
            {
                return Err(Error::Invalid);
            }
            return Ok((
                KindSpec::Bytes {
                    length: (width / 8) as u32,
                },
                if self.kind == "object" {
                    Domain::Object
                } else {
                    Domain::Bytes
                },
            ));
        }
        if !(1..=64).contains(&width) {
            return Err(Error::Invalid);
        }
        let bits = width as u8;
        let (Some(&low), Some(&high)) = (self.min, self.max) else {
            return Err(Error::Invalid);
        };
        match self.kind {
            "int" => {
                let (lo, hi) = (i64::from_le_bytes(low), i64::from_le_bytes(high));
                if lo > hi || lo < i64::MIN >> (64 - bits) || hi > i64::MAX >> (64 - bits) {
                    return Err(Error::Invalid);
                }
                Ok((KindSpec::Signed { bits }, Domain::Signed(lo, hi)))
            }
            "uint" | "enum" => {
                let (lo, hi) = (u64::from_le_bytes(low), u64::from_le_bytes(high));
                if lo > hi || hi > u64::MAX >> (64 - bits) {
                    return Err(Error::Invalid);
                }
                let domain = if let Some(pin) = self.dictionary {
                    dictionary(assets.record(pin, meter)?, lo, hi, meter)?
                } else {
                    Domain::Unsigned(lo, hi)
                };
                Ok((KindSpec::Unsigned { bits }, domain))
            }
            _ => Err(Error::Invalid),
        }
    }
}

struct Placement {
    first: u64,
    width: u64,
    stride: u64,
    presence: Option<u64>,
}

impl Placement {
    fn read(
        fields: &mut Fields<'_>,
        spec: &Description<'_>,
        ends: &[u64],
        meter: &mut Meter,
    ) -> Result<Self, Error> {
        fields.record(5)?;
        if fields.uint()? != spec.wire {
            return Err(Error::Invalid);
        }
        let first = fields.uint()?;
        let width = fields.uint()?;
        let stride = fields.uint()?;
        let presence = fields.option(Fields::uint)?;
        if width == 0 || stride < width {
            return Err(Error::Invalid);
        }
        let last = (spec.count - 1)
            .checked_mul(stride)
            .and_then(|delta| first.checked_add(delta))
            .and_then(|start| start.checked_add(width - 1))
            .ok_or(Error::Overflow)?;
        let last_presence = presence
            .map(|start| start.checked_add(spec.count - 1).ok_or(Error::Overflow))
            .transpose()?;
        let end = *ends.last().ok_or(Error::Invalid)?;
        if last >= end || last_presence.is_some_and(|bit| bit >= end) {
            return Err(Error::Invalid);
        }
        // Only a field element starting strictly before a page boundary
        // can straddle it. Test its remainder in the arithmetic progression.
        let begin = ends.partition_point(|&limit| limit <= first);
        let stop = ends.partition_point(|&limit| limit <= last);
        meter.debit(Resource::Work, (stop - begin) as u64)?;
        if ends[begin..stop]
            .iter()
            .any(|&limit| (limit - first - 1) % stride < width - 1)
        {
            return Err(Error::Invalid);
        }
        Ok(Self {
            first,
            width,
            stride,
            presence,
        })
    }
}

fn field(id: u32, kind: KindSpec, count: u64) -> Result<FieldSpec, Error> {
    use std::fmt::Write as _;
    let mut name = String::new();
    name.try_reserve_exact(10)?;
    write!(name, "{id}").map_err(|_| Error::Overflow)?;
    Ok(FieldSpec::new(id, name, kind, Some(count)))
}

impl Table {
    fn position(&self, id: u64) -> Result<usize, Error> {
        self.columns
            .binary_search_by_key(&id, |column| column.wire)
            .map_err(|_| Error::Invalid)
    }

    fn column(&self, id: u64) -> Result<&Column, Error> {
        Ok(&self.columns[self.position(id)?])
    }

    pub(super) fn access(&self, field: u64, index: u64) -> Result<super::Access, Error> {
        let column = self.column(field)?;
        let info = self.layout.describe(column.handle)?;
        let presence = info
            .presence
            .map(|id| self.layout.span(self.layout.field(id)?, index))
            .transpose()?;
        Ok(super::Access {
            field,
            index,
            value: self.layout.span(column.handle, index)?,
            presence,
        })
    }

    pub(super) fn read_parts<'a>(
        &self,
        access: super::Access,
        value: &'a [u8],
        presence: Option<u8>,
        assets: &Assets<'_>,
        meter: &mut Meter,
    ) -> Result<Option<Value<'a>>, Error> {
        let column = self.column(access.field)?;
        meter.debit(Resource::Work, value.len() as u64 + 1)?;
        let decoded = self
            .layout
            .read_parts(column.handle, access.index, value, presence)?;
        if let Some(element) = decoded {
            column.domain.check(element, assets, meter)?;
        }
        Ok(decoded)
    }

    pub(super) fn edit(
        &self,
        bytes: &mut [u8],
        changes: &[super::Change<'_>],
        assets: &Assets<'_>,
        meter: &mut Meter,
    ) -> Result<(), Error> {
        let mut view = self.open(bytes, assets, meter)?;
        for &change in changes {
            meter.debit(Resource::Fields, 1)?;
            let column = self.column(change.field)?;
            let value = change.value.map(|bytes| column.decode(bytes)).transpose()?;
            if let Some(value) = value {
                column.domain.check(value, assets, meter)?;
            }
            view.write(column.handle, change.index, value)?;
        }
        Ok(())
    }

    pub(super) fn check_transfer(
        &self,
        field: u64,
        rows: std::slice::ChunksExact<'_, u8>,
        assets: &Assets<'_>,
        meter: &mut Meter,
    ) -> Result<(), Error> {
        let column = self.column(field)?;
        // Check every field before modifying even the private tentative image.
        let optional = self.layout.describe(column.handle)?.presence.is_some();
        for row in rows {
            match row {
                [0, data @ ..] if optional && data.iter().all(|&b| b == 0) => {}
                [1, data @ ..] => {
                    let value = column.decode(data).map_err(|_| Error::Trap)?;
                    column
                        .domain
                        .check(value, assets, meter)
                        .map_err(|error| match error {
                            Error::Invalid => Error::Trap,
                            other => other,
                        })?;
                }
                _ => return Err(Error::Trap),
            }
        }
        Ok(())
    }

    pub(super) fn write_transfer(
        &self,
        image: &mut StateImage<&mut [u8]>,
        field: u64,
        first: u64,
        rows: std::slice::ChunksExact<'_, u8>,
    ) -> Result<(), Error> {
        let column = self.column(field)?;
        for (i, row) in rows.enumerate() {
            let value = (row[0] == 1)
                .then(|| column.decode(&row[1..]))
                .transpose()?;
            image.write(column.handle, first + i as u64, value)?;
        }
        Ok(())
    }

    pub(super) fn compile(
        schema: &[u8],
        layout: &[u8],
        pages: &[u32],
        assets: &Assets<'_>,
        meter: &mut Meter,
    ) -> Result<Self, Error> {
        let mut schema = Fields::new(schema);
        let mut layout = Fields::new(layout);
        let count = schema.array()?;
        if count > 4096 {
            return Err(Error::Capacity {
                resource: Resource::Fields,
                requested: count,
            });
        }
        if count == 0 || layout.array()? != count {
            return Err(Error::Invalid);
        }
        meter.debit(Resource::Fields, count)?;
        let mut ends = Vec::new();
        ends.try_reserve_exact(pages.len())?;
        let mut size = 0;
        for &page in pages {
            size += u64::from(page);
            ends.push(size * 8);
        }
        let mut columns = Vec::new();
        let mut fields = Vec::new();
        let mut placements = Vec::new();
        columns.try_reserve_exact(count as usize)?;
        fields.try_reserve_exact(2 * count as usize)?;
        placements.try_reserve_exact(2 * count as usize)?;
        let mut previous = 0;
        let mut occurrences = 0_u64;
        let mut dictionaries = 0_u64;
        let mut sparse = 0_u64;
        let mut widths = 0_u64;
        for index in 0..count as u32 {
            let desc = Description::read(&mut schema, previous)?;
            previous = desc.wire;
            let place = Placement::read(&mut layout, &desc, &ends, meter)?;
            if desc.dictionary.is_some() {
                dictionaries += 1;
                if dictionaries > 1024 {
                    return Err(Error::Capacity {
                        resource: Resource::References,
                        requested: dictionaries,
                    });
                }
            }
            let (kind, domain) = desc.lower(place.width, assets, meter)?;
            if desc.count > 1 && place.stride != place.width {
                sparse += 1;
                widths += place.width;
            }
            let id = 2 * index + 1;
            fields.push(field(id, kind, desc.count)?);
            placements.push(PlacementSpec {
                field: id,
                bit_offset: place.first,
                stride_bits: place.stride,
                big_endian: false,
            });
            if let Some(offset) = place.presence {
                fields.push(field(id + 1, KindSpec::Presence { of: id }, desc.count)?);
                placements.push(PlacementSpec {
                    field: id + 1,
                    bit_offset: offset,
                    stride_bits: 1,
                    big_endian: false,
                });
            }
            occurrences = occurrences.checked_add(desc.count).ok_or(Error::Overflow)?;
            columns.push((
                desc.wire,
                super::copy(desc.unit.as_bytes())?,
                desc.dictionary,
                desc.count,
                domain,
                place.width.div_ceil(8) as usize,
                id,
            ));
        }
        schema.finish()?;
        layout.finish()?;
        // The model collapses dense runs (including presence) to a single
        // interval. Each pair of sparse runs examines at most the sum of
        // their widths in candidate differences. Charge this upper bound
        // before compilation. The linear term covers sorting and the two
        // internal handle pins, separate from the P12 wire hashes.
        // At most 8192 runs, 4096 sparse widths of at most 524288 bits
        // and 4096 counts bounded by the 2^31 bit image fit in u64.
        let runs = fields.len() as u64;
        let compilation = runs * runs + widths * sparse.saturating_sub(1) + runs * 128 + 192;
        meter.debit(Resource::Work, occurrences + compilation)?;
        let layout = Layout::compile_shared(LayoutSpec {
            schema: SchemaSpec {
                fields,
                records: vec![],
                dictionaries: vec![],
                tables: vec![],
            },
            physical: PhysicalSpec {
                size,
                placements,
                reserved: vec![],
            },
        })?;
        let mut compiled = Vec::new();
        compiled.try_reserve_exact(columns.len())?;
        for (wire, unit, dictionary, count, domain, size, id) in columns {
            compiled.push(Column {
                wire,
                unit,
                dictionary,
                count,
                domain,
                size,
                handle: layout.field(id)?,
            });
        }
        Ok(Self {
            layout,
            columns: compiled,
            occurrences,
        })
    }

    pub(super) fn open<B: AsRef<[u8]>>(
        &self,
        bytes: B,
        assets: &Assets<'_>,
        meter: &mut Meter,
    ) -> Result<StateImage<B>, Error> {
        meter.debit(Resource::Fields, self.occurrences)?;
        meter.debit(
            Resource::Work,
            // At most 8192 runs participate in the span heap. A pop and
            // push take at most 14 levels each, plus two field visits.
            30 * self.occurrences + bytes.as_ref().len() as u64,
        )?;
        // This short-lived model view exports no patches or epoch handles.
        // Only Release owns the wire instance, epoch and admitted layout.
        let epoch = Epoch {
            instance: InstanceId([0; 16]),
            sequence: 0,
        };
        let image = StateImage::open(
            self.layout.try_clone().map_err(|_| {
                AccessError::Storage(purrdf_lex::allocation::StorageError::SizeOverflow)
            })?,
            epoch,
            bytes,
        )?;
        for column in &self.columns {
            for index in 0..column.count {
                if let Some(value) = image.read(column.handle, index)? {
                    column.domain.check(value, assets, meter)?;
                }
            }
        }
        Ok(image)
    }
}

impl super::Release<'_> {
    /// Read a single field in the verified selection. The grant must check
    /// the independent current head, actor, audience and all requested bits.
    /// A field write grant grants no read access. The returned bytes borrow
    /// the verified image and cannot cross a generation change.
    ///
    /// # Errors
    /// Refuse a foreign selection, undeclared field, invalid index,
    /// exhausted budget or denied disclosure before returning any value.
    pub fn read<'image>(
        &self,
        selected: &'image super::Recovery,
        field: u64,
        index: u64,
        grant: impl FnOnce(super::Head, super::Access) -> Result<(), Error>,
        meter: &mut Meter,
    ) -> Result<Option<Value<'image>>, Error> {
        if selected.head.release != self.admission.release
            || selected.head.definition != self.admission.definition
        {
            return Err(Error::Mismatch);
        }
        self.fields.read_checked(
            &selected.image,
            field,
            index,
            |access| grant(selected.head, access),
            meter,
        )
    }
}

impl Table {
    pub(super) fn read_checked<'image, B: AsRef<[u8]>>(
        &self,
        image: &'image StateImage<B>,
        field: u64,
        index: u64,
        grant: impl FnOnce(super::Access) -> Result<(), Error>,
        meter: &mut Meter,
    ) -> Result<Option<Value<'image>>, Error> {
        meter.debit(Resource::Fields, 1)?;
        grant(self.access(field, index)?)?;
        let column = self.column(field)?;
        meter.debit(Resource::Work, column.size as u64 + 1)?;
        Ok(image.read(column.handle, index)?)
    }
}

impl Column {
    fn decode<'a>(&self, bytes: &'a [u8]) -> Result<Value<'a>, Error> {
        if bytes.len() != self.size {
            return Err(Error::Invalid);
        }
        if matches!(self.domain, Domain::Bytes | Domain::Object) {
            return Ok(Value::Bytes(bytes));
        }
        let signed = matches!(self.domain, Domain::Signed(..));
        let negative = signed && bytes.last().is_some_and(|b| b & 0x80 != 0);
        let mut number = [if negative { 0xff } else { 0 }; 8];
        number
            .get_mut(..bytes.len())
            .ok_or(Error::Invalid)?
            .copy_from_slice(bytes);
        Ok(if signed {
            Value::Signed(i64::from_le_bytes(number))
        } else {
            Value::Unsigned(u64::from_le_bytes(number))
        })
    }
}

impl Domain {
    fn check(&self, value: Value<'_>, assets: &Assets<'_>, meter: &mut Meter) -> Result<(), Error> {
        match (self, value) {
            (Self::Signed(lo, hi), Value::Signed(v)) if *lo <= v && v <= *hi => Ok(()),
            (Self::Unsigned(lo, hi), Value::Unsigned(v)) if *lo <= v && v <= *hi => Ok(()),
            (Self::Codes(codes), Value::Unsigned(v)) if codes.binary_search(&v).is_ok() => Ok(()),
            (Self::Bytes, Value::Bytes(_)) => Ok(()),
            (Self::Object, Value::Bytes(bytes)) => {
                let digest: &Digest = bytes.try_into().map_err(|_| Error::Invalid)?;
                assets.object(digest, meter)
            }
            _ => Err(Error::Invalid),
        }
    }
}
