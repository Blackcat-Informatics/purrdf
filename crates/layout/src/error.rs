// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Typed refusals of layout compilation and image access.

use std::fmt;

use purrdf_lex::allocation::StorageError;

use super::{Epoch, Pin};

/// What occupies a bit range of the image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Occupant {
    /// The field with this identifier.
    Field(u32),
    /// The reserved region at this position of the declaration.
    Reserved(u32),
}

impl thin_rust_error::StructuredError for Occupant {
    thin_rust_error::error_visit! {
        Field(id) => "layout-occupant-field" { "id" => Unsigned(u128::from(*id)) },
        Reserved(index) => "layout-occupant-reserved" { "index" => Unsigned(u128::from(*index)) },
    }
}

impl fmt::Display for Occupant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Field(id) => write!(f, "field {id}"),
            Self::Reserved(index) => write!(f, "reserved region {index}"),
        }
    }
}

/// A layout declaration that cannot be compiled. Compilation refuses before
/// any image is allocated or any span is exposed.
#[derive(Debug)]
#[non_exhaustive]
pub enum LayoutError {
    /// Two declarations of one kind share an identifier.
    DuplicateId {
        /// The identifier space: field, record, dictionary, table or placement.
        space: &'static str,
        /// The repeated identifier.
        id: u32,
    },
    /// Two declarations of one kind share a name.
    DuplicateName {
        /// The name space: field, record, dictionary, table or entry.
        space: &'static str,
        /// The repeated name.
        name: String,
    },
    /// A name is empty.
    EmptyName {
        /// The name space.
        space: &'static str,
        /// The identifier of the unnamed declaration.
        id: u32,
    },
    /// A reference names an identifier that is not declared.
    Unknown {
        /// The missing identifier's space: field, dictionary or table.
        space: &'static str,
        /// The declaration holding the reference.
        holder: u32,
        /// The missing identifier.
        id: u32,
    },
    /// A width is outside 1 to 64 bits, or a byte string is empty or longer
    /// than `2^29 - 1` bytes, whose width does not fit in 32 bits.
    InvalidWidth {
        /// The field.
        field: u32,
        /// The declared width in bits.
        bits: u64,
    },
    /// An array declares zero elements.
    EmptyArray {
        /// The field.
        field: u32,
    },
    /// Elements would overlap their neighbours.
    InvalidStride {
        /// The field.
        field: u32,
        /// The declared stride in bits.
        stride: u64,
        /// The element width in bits.
        width: u64,
    },
    /// A byte-aligned representation is placed off a byte boundary.
    Misaligned {
        /// The field.
        field: u32,
        /// The unmet alignment requirement.
        reason: &'static str,
    },
    /// Computing a span overflows 64-bit arithmetic.
    Overflow {
        /// The field or region whose span overflows.
        occupant: Occupant,
    },
    /// A reserved region covers no bits.
    EmptyRegion {
        /// The region's position in the declaration.
        region: u32,
    },
    /// A span ends past the image.
    OutOfBounds {
        /// The field or region.
        occupant: Occupant,
        /// The first bit after the span.
        end_bit: u64,
        /// The image size in bits.
        size_bits: u64,
    },
    /// Two spans share a bit.
    Overlap {
        /// The earlier occupant.
        first: Occupant,
        /// The occupant starting inside it.
        second: Occupant,
        /// The first shared bit.
        bit: u64,
    },
    /// Deciding whether two interleaved arrays share a bit would examine more
    /// work than the declaration may spend: the candidate offsets of the pair,
    /// or the elements of its shorter array when that is fewer.
    OverlapCheckTooCostly {
        /// The occupant that starts earlier.
        first: Occupant,
        /// The other occupant.
        second: Occupant,
        /// The work the pair needs, in checks.
        candidates: u64,
        /// The most checks one pair may need.
        limit: u64,
    },
    /// A schema field has no placement.
    Unplaced {
        /// The field.
        field: u32,
    },
    /// A dictionary cannot serve its fields.
    Dictionary {
        /// The dictionary.
        dictionary: u32,
        /// The unmet requirement.
        reason: &'static str,
    },
    /// A table cannot serve its fields.
    Table {
        /// The table.
        table: u32,
        /// The unmet requirement.
        reason: &'static str,
    },
    /// A presence map does not govern exactly one compatible field.
    Presence {
        /// The presence field.
        field: u32,
        /// The unmet requirement.
        reason: &'static str,
    },
    /// A record's members cannot be accessed together.
    Record {
        /// The record.
        record: u32,
        /// The unmet requirement.
        reason: &'static str,
    },
    /// The image is larger than this target can address.
    ImageTooLarge {
        /// The declared size in bytes.
        size: u64,
    },
    /// The compiled identity differs from the pinned release identity.
    PinMismatch {
        /// The identity space: schema or layout.
        space: &'static str,
        /// The pinned identity.
        expected: Pin,
        /// The identity of the declaration.
        actual: Pin,
    },
    /// Descriptor storage was refused.
    Storage(StorageError),
    /// Sharing the layout failed.
    Shared(purrdf_lex::allocation::SharedAllocError),
}

impl thin_rust_error::StructuredError for LayoutError {
    thin_rust_error::error_visit! {
        DuplicateId { space, id } => "layout-duplicate-id" {
            "space" => Code(space), "id" => Unsigned(u128::from(*id))
        },
        DuplicateName { space, name } => "layout-duplicate-name" {
            "space" => Code(space), "name" => Text(name)
        },
        EmptyName { space, id } => "layout-empty-name" {
            "space" => Code(space), "id" => Unsigned(u128::from(*id))
        },
        Unknown { space, holder, id } => "layout-unknown-reference" {
            "space" => Code(space), "holder" => Unsigned(u128::from(*holder)),
            "id" => Unsigned(u128::from(*id))
        },
        InvalidWidth { field, bits } => "layout-invalid-width" {
            "field" => Unsigned(u128::from(*field)), "bits" => Unsigned(u128::from(*bits))
        },
        EmptyArray { field } => "layout-empty-array" { "field" => Unsigned(u128::from(*field)) },
        InvalidStride { field, stride, width } => "layout-invalid-stride" {
            "field" => Unsigned(u128::from(*field)), "stride" => Unsigned(u128::from(*stride)),
            "width" => Unsigned(u128::from(*width))
        },
        Misaligned { field, reason } => "layout-misaligned" {
            "field" => Unsigned(u128::from(*field)), "reason" => Text(reason)
        },
        Overflow { occupant } => "layout-span-overflow" { "occupant" => Record(occupant) },
        EmptyRegion { region } => "layout-empty-region" { "region" => Unsigned(u128::from(*region)) },
        OverlapCheckTooCostly { first, second, candidates, limit } => "layout-overlap-check-too-costly" {
            "first" => Record(first), "second" => Record(second),
            "candidates" => Unsigned(u128::from(*candidates)), "limit" => Unsigned(u128::from(*limit))
        },
        OutOfBounds { occupant, end_bit, size_bits } => "layout-out-of-bounds" {
            "occupant" => Record(occupant), "end-bit" => Unsigned(u128::from(*end_bit)),
            "size-bits" => Unsigned(u128::from(*size_bits))
        },
        Overlap { first, second, bit } => "layout-overlap" {
            "first" => Record(first), "second" => Record(second),
            "bit" => Unsigned(u128::from(*bit))
        },
        Unplaced { field } => "layout-unplaced-field" { "field" => Unsigned(u128::from(*field)) },
        Dictionary { dictionary, reason } => "layout-dictionary" {
            "dictionary" => Unsigned(u128::from(*dictionary)), "reason" => Text(reason)
        },
        Table { table, reason } => "layout-table" {
            "table" => Unsigned(u128::from(*table)), "reason" => Text(reason)
        },
        Presence { field, reason } => "layout-presence" {
            "field" => Unsigned(u128::from(*field)), "reason" => Text(reason)
        },
        Record { record, reason } => "layout-record" {
            "record" => Unsigned(u128::from(*record)), "reason" => Text(reason)
        },
        ImageTooLarge { size } => "layout-image-too-large" { "size" => ByteCount(u128::from(*size)) },
        PinMismatch { space, expected, actual } => "layout-pin-mismatch" {
            "space" => Code(space), "expected" => Bytes(expected.as_bytes()),
            "actual" => Bytes(actual.as_bytes())
        },
        Shared(cause)=>"layout-shared"{"cause"=>Cause(cause)},
        Storage(cause) => "layout-storage" { "cause" => Cause(cause) },
    }
}

impl fmt::Display for LayoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateId { space, id } => write!(f, "duplicate {space} identifier {id}"),
            Self::DuplicateName { space, name } => write!(f, "duplicate {space} name {name:?}"),
            Self::EmptyName { space, id } => write!(f, "{space} {id} has an empty name"),
            Self::Unknown { space, holder, id } => {
                write!(f, "declaration {holder} names unknown {space} {id}")
            }
            Self::InvalidWidth { field, bits } => {
                write!(
                    f,
                    "field {field} declares an unsupported width of {bits} bits"
                )
            }
            Self::EmptyArray { field } => write!(f, "field {field} declares zero elements"),
            Self::InvalidStride {
                field,
                stride,
                width,
            } => write!(
                f,
                "field {field} has a stride of {stride} bits, narrower than its {width}-bit elements"
            ),
            Self::Misaligned { field, reason } => write!(f, "field {field}: {reason}"),
            Self::Overflow { occupant } => write!(f, "the span of {occupant} overflows"),
            Self::EmptyRegion { region } => {
                write!(f, "reserved region {region} covers no bits")
            }
            Self::OverlapCheckTooCostly {
                first,
                second,
                candidates,
                limit,
            } => write!(
                f,
                "{first} and {second} interleave so finely that proving them disjoint needs {candidates} checks, above the limit of {limit}"
            ),
            Self::OutOfBounds {
                occupant,
                end_bit,
                size_bits,
            } => write!(
                f,
                "{occupant} ends at bit {end_bit}, past the {size_bits}-bit image"
            ),
            Self::Overlap { first, second, bit } => {
                write!(f, "{first} and {second} share bit {bit}")
            }
            Self::Unplaced { field } => write!(f, "field {field} has no placement"),
            Self::Dictionary { dictionary, reason } => {
                write!(f, "dictionary {dictionary}: {reason}")
            }
            Self::Table { table, reason } => write!(f, "table {table}: {reason}"),
            Self::Presence { field, reason } => write!(f, "presence field {field}: {reason}"),
            Self::Record { record, reason } => write!(f, "record {record}: {reason}"),
            Self::ImageTooLarge { size } => {
                write!(f, "an image of {size} bytes is not addressable here")
            }
            Self::PinMismatch {
                space,
                expected,
                actual,
            } => write!(f, "{space} pin {actual} differs from the pinned {expected}"),
            Self::Storage(error) => error.fmt(f),
            Self::Shared(error) => error.fmt(f),
        }
    }
}

thin_rust_error::error_sources!(LayoutError, Storage, Shared);

thin_rust_error::variant_from!(LayoutError { Storage(StorageError) });

/// A refused image access. A refused write leaves every byte of the image as
/// it was.
#[derive(Debug)]
#[non_exhaustive]
pub enum AccessError {
    /// The handle or patch was resolved against another layout.
    StaleLayout {
        /// The layout pin the handle or patch expects.
        expected: Pin,
        /// The layout pin of the image.
        actual: Pin,
    },
    /// The patch was staged against another epoch of the image.
    StaleEpoch {
        /// The epoch the patch was staged against.
        expected: Epoch,
        /// The epoch of the image.
        actual: Epoch,
    },
    /// The layout has no field or record with this identifier.
    Unknown {
        /// The identifier space: field or record.
        space: &'static str,
        /// The identifier.
        id: u32,
    },
    /// An element index is at or past the field's count.
    IndexOutOfRange {
        /// The field.
        field: u32,
        /// The first refused index.
        index: u64,
        /// The element count.
        count: u64,
    },
    /// The value or operation does not match the field's kind.
    KindMismatch {
        /// The field.
        field: u32,
        /// The kind of the field.
        kind: &'static str,
    },
    /// An integer does not fit the field's width.
    Overflow {
        /// The field.
        field: u32,
        /// The refused value.
        value: i128,
        /// The field width in bits.
        bits: u8,
    },
    /// An enum code is not in the field's dictionary.
    InvalidEnum {
        /// The field.
        field: u32,
        /// The refused code.
        code: u64,
    },
    /// A reference is past the end of the field's table.
    BadReference {
        /// The field.
        field: u32,
        /// The refused position.
        reference: u64,
        /// The number of values in the table.
        len: u64,
    },
    /// A byte string has the wrong length.
    BytesLength {
        /// The field.
        field: u32,
        /// The declared length.
        expected: u32,
        /// The supplied length.
        actual: usize,
    },
    /// Absence was written to a field without a presence map.
    NotOptional {
        /// The field.
        field: u32,
    },
    /// Bulk access covers fields without a presence map; a governed field is
    /// read and written by element or record.
    Governed {
        /// The governed field.
        field: u32,
    },
    /// A presence map changes only through the field it governs.
    PresenceManaged {
        /// The presence field.
        field: u32,
    },
    /// A record access supplied the wrong number of member values.
    RecordArity {
        /// The record.
        record: u32,
        /// The member count.
        expected: usize,
        /// The supplied count.
        actual: usize,
    },
    /// The image length differs from the layout.
    ImageSize {
        /// The layout size in bytes.
        expected: usize,
        /// The supplied length.
        actual: usize,
    },
    /// The image is not canonical: a padding bit or the value of an absent
    /// element is set.
    Noncanonical {
        /// The first nonzero bit.
        bit: u64,
    },
    /// The image stores a code its layout does not admit.
    InvalidStored {
        /// The field.
        field: u32,
        /// The element index.
        index: u64,
        /// The unmet requirement.
        reason: &'static str,
    },
    /// Two layouts give one field identifier incompatible domains.
    Incompatible {
        /// The field.
        field: u32,
    },
    /// Image or patch storage was refused.
    Storage(StorageError),
    /// Sharing the layout failed.
    Shared(purrdf_lex::allocation::SharedCloneError),
}

impl thin_rust_error::StructuredError for AccessError {
    thin_rust_error::error_visit! {
        StaleLayout { expected, actual } => "layout-stale" {
            "expected" => Bytes(expected.as_bytes()), "actual" => Bytes(actual.as_bytes())
        },
        StaleEpoch { expected, actual } => "layout-stale-epoch" {
            "expected-instance" => Bytes(&expected.instance.0),
            "expected-sequence" => Unsigned(u128::from(expected.sequence)),
            "actual-instance" => Bytes(&actual.instance.0),
            "actual-sequence" => Unsigned(u128::from(actual.sequence))
        },
        Unknown { space, id } => "layout-unknown" {
            "space" => Code(space), "id" => Unsigned(u128::from(*id))
        },
        IndexOutOfRange { field, index, count } => "layout-index-out-of-range" {
            "field" => Unsigned(u128::from(*field)), "index" => Unsigned(u128::from(*index)),
            "count" => Unsigned(u128::from(*count))
        },
        KindMismatch { field, kind } => "layout-kind-mismatch" {
            "field" => Unsigned(u128::from(*field)), "kind" => Code(kind)
        },
        Overflow { field, value, bits } => "layout-value-overflow" {
            "field" => Unsigned(u128::from(*field)), "value" => Signed(*value),
            "bits" => Unsigned(u128::from(*bits))
        },
        InvalidEnum { field, code } => "layout-invalid-enum" {
            "field" => Unsigned(u128::from(*field)), "code" => Unsigned(u128::from(*code))
        },
        BadReference { field, reference, len } => "layout-bad-reference" {
            "field" => Unsigned(u128::from(*field)), "reference" => Unsigned(u128::from(*reference)),
            "len" => Unsigned(u128::from(*len))
        },
        BytesLength { field, expected, actual } => "layout-bytes-length" {
            "field" => Unsigned(u128::from(*field)), "expected" => ByteCount(u128::from(*expected)),
            "actual" => ByteCount(*actual as u128)
        },
        NotOptional { field } => "layout-not-optional" { "field" => Unsigned(u128::from(*field)) },
        Governed { field } => "layout-governed-bulk" { "field" => Unsigned(u128::from(*field)) },
        PresenceManaged { field } => "layout-presence-managed" {
            "field" => Unsigned(u128::from(*field))
        },
        RecordArity { record, expected, actual } => "layout-record-arity" {
            "record" => Unsigned(u128::from(*record)), "expected" => Unsigned(*expected as u128),
            "actual" => Unsigned(*actual as u128)
        },
        ImageSize { expected, actual } => "layout-image-size" {
            "expected" => ByteCount(*expected as u128), "actual" => ByteCount(*actual as u128)
        },
        Noncanonical { bit } => "layout-noncanonical" { "bit" => Unsigned(u128::from(*bit)) },
        InvalidStored { field, index, reason } => "layout-invalid-stored" {
            "field" => Unsigned(u128::from(*field)), "index" => Unsigned(u128::from(*index)),
            "reason" => Text(reason)
        },
        Incompatible { field } => "layout-incompatible" { "field" => Unsigned(u128::from(*field)) },
        Shared(cause)=>"layout-access-shared"{"cause"=>Cause(cause)},
        Storage(cause) => "layout-access-storage" { "cause" => Cause(cause) },
    }
}

impl fmt::Display for AccessError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StaleLayout { expected, actual } => {
                write!(f, "expected layout {expected}, the image has {actual}")
            }
            Self::StaleEpoch { expected, actual } if expected.instance != actual.instance => {
                write!(f, "the patch is for another instance")
            }
            Self::StaleEpoch { expected, actual } => write!(
                f,
                "expected epoch {}, the image is at {}",
                expected.sequence, actual.sequence
            ),
            Self::Unknown { space, id } => write!(f, "the layout has no {space} {id}"),
            Self::IndexOutOfRange {
                field,
                index,
                count,
            } => write!(f, "index {index} of field {field} is not below {count}"),
            Self::KindMismatch { field, kind } => {
                write!(f, "field {field} holds {kind} values")
            }
            Self::Overflow { field, value, bits } => {
                write!(f, "{value} does not fit the {bits}-bit field {field}")
            }
            Self::InvalidEnum { field, code } => {
                write!(f, "code {code} is not in the dictionary of field {field}")
            }
            Self::BadReference {
                field,
                reference,
                len,
            } => write!(
                f,
                "reference {reference} of field {field} is past its {len}-value table"
            ),
            Self::BytesLength {
                field,
                expected,
                actual,
            } => write!(f, "field {field} holds {expected} bytes, not {actual}"),
            Self::NotOptional { field } => write!(f, "field {field} has no presence map"),
            Self::Governed { field } => {
                write!(f, "field {field} has a presence map; access it by element")
            }
            Self::PresenceManaged { field } => {
                write!(
                    f,
                    "presence field {field} changes only with its governed field"
                )
            }
            Self::RecordArity {
                record,
                expected,
                actual,
            } => write!(f, "record {record} has {expected} members, not {actual}"),
            Self::ImageSize { expected, actual } => {
                write!(f, "the layout holds {expected} bytes, the image {actual}")
            }
            Self::Noncanonical { bit } => write!(f, "noncanonical image bit {bit} is set"),
            Self::InvalidStored {
                field,
                index,
                reason,
            } => write!(f, "field {field} element {index}: {reason}"),
            Self::Incompatible { field } => {
                write!(f, "field {field} changes its domain between layouts")
            }
            Self::Storage(error) => error.fmt(f),
            Self::Shared(error) => error.fmt(f),
        }
    }
}

thin_rust_error::error_sources!(AccessError, Storage, Shared);

thin_rust_error::variant_from!(AccessError { Storage(StorageError) });
