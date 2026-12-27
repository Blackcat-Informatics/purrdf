// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The owned layout declaration a release pins.
//! [`Layout::compile`](super::Layout::compile) validates it as a whole.
//!
//! Records, dictionaries, their entries and reserved regions read and write
//! JSON as strict records: members in declaration order, every member
//! required, and a missing, repeated or undeclared member refused.

/// A logical schema and the physical placement of each of its fields.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LayoutSpec {
    /// The fields, records, enum dictionaries and reference tables.
    pub schema: SchemaSpec,
    /// The image size and the bit position of every field.
    pub physical: PhysicalSpec,
}

/// The logical fields of a state image and the vocabularies they use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SchemaSpec {
    /// Every field, in any order. Identifiers and names are unique.
    pub fields: Vec<FieldSpec>,
    /// Named groups of fields that share one element count.
    pub records: Vec<RecordSpec>,
    /// Enum code dictionaries.
    pub dictionaries: Vec<DictionarySpec>,
    /// Immutable variable-size values addressed by reference fields.
    pub tables: Vec<TableSpec>,
}

/// One logical field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldSpec {
    /// The stable field identifier.
    pub id: u32,
    /// The stable field name.
    pub name: String,
    /// The value domain of one element.
    pub kind: KindSpec,
    /// The element count of an array. Absent declares a scalar.
    pub count: Option<u64>,
}

impl FieldSpec {
    /// A field with the stable identifier `id`, the stable `name`, the element
    /// `kind` and the array `count` (absent for a scalar).
    #[must_use]
    pub fn new(id: u32, name: String, kind: KindSpec, count: Option<u64>) -> Self {
        Self {
            id,
            name,
            kind,
            count,
        }
    }
}

/// The value domain of one field element.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KindSpec {
    /// An unsigned integer of `bits` bits.
    Unsigned {
        /// Width from 1 to 64.
        bits: u8,
    },
    /// A two's complement signed integer of `bits` bits.
    Signed {
        /// Width from 1 to 64.
        bits: u8,
    },
    /// An integer count of `10^exponent` units.
    Scaled {
        /// Width from 1 to 64.
        bits: u8,
        /// Whether the stored count is two's complement.
        signed: bool,
        /// The decimal exponent of one stored count.
        exponent: i8,
        /// The caller's unit identifier. It is never interpreted.
        unit: String,
    },
    /// One bit, set for true.
    Boolean,
    /// A code from a declared dictionary.
    Enum {
        /// Width from 1 to 64.
        bits: u8,
        /// The identifier of the dictionary that admits the codes.
        dictionary: u32,
    },
    /// A fixed number of bytes.
    ///
    /// The width in bits must fit in 32 bits, so the length is at most
    /// `2^29 - 1` bytes; a longer string is refused with
    /// [`LayoutError::InvalidWidth`](super::LayoutError::InvalidWidth).
    Bytes {
        /// The exact byte length, from one to `2^29 - 1`.
        length: u32,
    },
    /// The position of a value in a declared immutable table.
    Reference {
        /// Width from 1 to 64.
        bits: u8,
        /// The identifier of the table.
        table: u32,
    },
    /// One bit per element of another field, set when that element is present.
    Presence {
        /// The identifier of the governed field.
        of: u32,
    },
}

/// A named group of fields read and written together by element.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordSpec {
    /// The stable record identifier.
    pub id: u32,
    /// The stable record name.
    pub name: String,
    /// The member field identifiers, in access order.
    pub members: Vec<u32>,
}

/// The admitted codes of enum fields.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DictionarySpec {
    /// The stable dictionary identifier.
    pub id: u32,
    /// The stable dictionary name.
    pub name: String,
    /// The admitted codes and their names.
    pub entries: Vec<EntrySpec>,
}

/// One admitted enum code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntrySpec {
    /// The stored code.
    pub code: u64,
    /// The caller's name for the code.
    pub name: String,
}

/// Immutable variable-size values that reference fields address by position.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableSpec {
    /// The stable table identifier.
    pub id: u32,
    /// The stable table name.
    pub name: String,
    /// The distinct values, addressed by their position.
    pub values: Vec<Vec<u8>>,
}

/// The size of an image and the placement of every field in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhysicalSpec {
    /// The image size in bytes.
    pub size: u64,
    /// Exactly one placement per schema field.
    pub placements: Vec<PlacementSpec>,
    /// Bit ranges that no field occupies and writes never change.
    pub reserved: Vec<RegionSpec>,
}

/// The bit position of one field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlacementSpec {
    /// The placed field identifier.
    pub field: u32,
    /// The bit offset of element zero from the start of the image.
    pub bit_offset: u64,
    /// The distance in bits between consecutive elements. Zero packs the
    /// elements densely at their own width.
    pub stride_bits: u64,
    /// Store each element's bytes most significant first. Only byte-aligned
    /// fields whose width is a whole number of bytes can be big-endian.
    pub big_endian: bool,
}

/// A reserved bit range.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegionSpec {
    /// The first reserved bit.
    pub bit_offset: u64,
    /// The number of reserved bits, at least one.
    pub bits: u64,
}

purrdf_lex::json_record!(RecordSpec as "struct RecordSpec" {
    "id" => id: required,
    "name" => name: required,
    "members" => members: required,
});

purrdf_lex::json_record!(DictionarySpec as "struct DictionarySpec" {
    "id" => id: required,
    "name" => name: required,
    "entries" => entries: required,
});

purrdf_lex::json_record!(EntrySpec as "struct EntrySpec" {
    "code" => code: required,
    "name" => name: required,
});

purrdf_lex::json_record!(RegionSpec as "struct RegionSpec" {
    "bit_offset" => bit_offset: required,
    "bits" => bits: required,
});
