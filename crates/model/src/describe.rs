// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use crate::{EnumTag, TemporalKind};

/// A function that yields one shallow model description. Following child
/// edges is explicit, so a recursive model need not build a recursive object.
pub type DescriptionFn = fn() -> Description;

/// Inspect a model's value shapes without an instance of it.
pub trait Describe {
    /// Return the description at the root of the model.
    fn describe() -> Description;
}

/// One described model node and its immediate child edges.
#[derive(Clone, Copy, Debug)]
pub struct Description {
    /// Application model name, if one is defined.
    pub name: Option<&'static str>,
    /// The shape of values represented by this node.
    pub shape: Shape,
}

/// One named record field.
#[derive(Clone, Copy, Debug)]
pub struct FieldDescription {
    /// The field's model name.
    pub name: &'static str,
    /// The field's value model.
    pub value: DescriptionFn,
}

/// One element in the declaration order of a record with an explicit read mapping.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum RecordMember {
    /// One named field, its accepted read names, and its absence rule.
    Field {
        /// Canonical name and value description.
        description: FieldDescription,
        /// Additional accepted input names.
        aliases: &'static [&'static str],
        /// Whether input must supply this field.
        required: bool,
    },
    /// A child record whose fields appear in the enclosing record.
    Flatten(DescriptionFn),
}

/// One positional member whose presence is described separately from its value.
#[derive(Clone, Copy, Debug)]
pub struct PositionDescription {
    /// The member's value description.
    pub value: DescriptionFn,
    /// Whether input must supply this member.
    pub required: bool,
}

/// One enumerated model alternative.
#[derive(Clone, Copy, Debug)]
pub struct VariantDescription {
    /// The variant's model name.
    pub name: &'static str,
    /// Its unit, newtype, tuple or record payload.
    pub payload: VariantPayload,
}

/// An additional accepted wire name for a variant.
#[derive(Clone, Copy, Debug)]
pub struct VariantAlias {
    /// The additional accepted name.
    pub name: &'static str,
    /// The variant's ordinal in its description.
    pub ordinal: u32,
}

/// Descriptive shape of a variant payload.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum VariantPayload {
    /// No payload.
    Unit,
    /// A single mapped child.
    Newtype(DescriptionFn),
    /// Positional mapped members.
    Tuple(&'static [DescriptionFn]),
    /// Named mapped fields.
    Record(&'static [FieldDescription]),
    /// A record with aliases, defaults or flattened child records.
    MappedRecord(&'static [RecordMember]),
    /// A newtype payload whose value can be absent in the input.
    MappedNewtype(PositionDescription),
    /// Positional members with explicit input presence rules.
    MappedTuple(&'static [PositionDescription]),
}

/// A format-independent model shape. Its children are descriptor functions,
/// not recursively materialized descriptions.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum Shape {
    /// A Boolean.
    Bool,
    /// A signed integer with the given bit width.
    Signed(u32),
    /// An unsigned integer with the given bit width.
    Unsigned(u32),
    /// A single-precision IEEE float.
    Float32,
    /// A double-precision IEEE float.
    Float64,
    /// A Unicode scalar value.
    Char,
    /// Unicode text.
    Text,
    /// Binary data.
    Bytes,
    /// Calendar or clock data of one temporal kind.
    Temporal(TemporalKind),
    /// Unit.
    Unit,
    /// An optional child.
    Option(DescriptionFn),
    /// A variable-length sequence.
    Sequence(DescriptionFn),
    /// Positional fields in model order.
    Tuple(&'static [DescriptionFn]),
    /// Typed keys and values without a wire-specific key representation.
    Map {
        /// Key type.
        key: DescriptionFn,
        /// Mapped value type.
        value: DescriptionFn,
    },
    /// Named fields in model order.
    Record(&'static [FieldDescription]),
    /// A record with aliases, defaults or child fields inserted at a flatten position.
    MappedRecord(&'static [RecordMember]),
    /// A distinct model wrapping one child.
    Newtype(DescriptionFn),
    /// A newtype with an explicit input presence rule.
    MappedNewtype(PositionDescription),
    /// Positional members with explicit input presence rules.
    MappedTuple(&'static [PositionDescription]),
    /// The complete ordered set of enum alternatives.
    Enum(&'static [VariantDescription]),
    /// An enum with explicit wire representation or additional read names.
    TaggedEnum {
        /// The enum's model alternatives.
        variants: &'static [VariantDescription],
        /// Additional accepted wire names.
        aliases: &'static [VariantAlias],
        /// How the format represents a selected alternative.
        tag: EnumTag,
    },
}
