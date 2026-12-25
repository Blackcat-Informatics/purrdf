// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! RDF terms of fixed state layout fields.
//!
//! A [`LayoutBinding`] assigns declared resource fields to layout fields. The
//! resource field's value representation decides the RDF form: an integer,
//! decimal, Boolean or binary literal datatype for numbers, flags and byte
//! strings, an `xsd:string` literal for a reference to a table of UTF-8
//! values, and an IRI reference for an enum whose entry names are absolute
//! IRIs. Every stored value reads back as a canonical term.

use std::borrow::Cow;
use std::fmt;

use purrdf_core::TermValue;
use purrdf_lex::allocation::{Memory, Resident, StorageError};
use purrdf_model::layout::{AccessError, EntrySpec, FieldRef, Kind, Layout, StateImage, Value};
use purrdf_model::{Scalar, Shape};
use purrdf_xsd::{XsdDatatype, XsdValue, value::ParsedValue};
use thin_rust_error::StructuredError;

use super::literal::{parse_scalar, scalar_text, validate_string};
use super::{Cardinality, Mapping, ValueError, ValueKind, text};

/// Whether a written literal may differ from its canonical form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TermFidelity {
    /// Store the value of any lexical form in the datatype's lexical space.
    /// A noncanonical form such as `"+02"` reads back canonical.
    Value,
    /// Refuse a lexical form that would not read back as the same term.
    Exact,
}

/// A refused layout binding or term access.
#[derive(Debug)]
#[non_exhaustive]
pub enum LayoutTermError {
    /// A resource field cannot be stored in its assigned layout field.
    Binding {
        /// The resource field name.
        field: &'static str,
        /// The unmet requirement.
        reason: &'static str,
    },
    /// The term is outside the field's representation.
    Value {
        /// The resource field name.
        field: &'static str,
        /// The native conversion refusal.
        cause: ValueError,
    },
    /// The term names no value the layout admits.
    Unadmitted {
        /// The resource field name.
        field: &'static str,
        /// The unmet requirement.
        reason: &'static str,
    },
    /// The image refused the access.
    Access(AccessError),
    /// Native storage was refused.
    Storage(StorageError),
}

impl StructuredError for LayoutTermError {
    thin_rust_error::error_visit! {
        Binding { field, reason } => "rdf-layout-binding" {
            "field" => Text(field), "reason" => Text(reason)
        },
        Value { field, cause } => "rdf-layout-value" {
            "field" => Text(field), "cause" => Cause(cause)
        },
        Unadmitted { field, reason } => "rdf-layout-unadmitted" {
            "field" => Text(field), "reason" => Text(reason)
        },
        Access(cause) => "rdf-layout-access" { "cause" => Cause(cause) },
        Storage(cause) => "rdf-layout-storage" { "cause" => Cause(cause) },
    }
}

impl fmt::Display for LayoutTermError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Binding { field, reason } => write!(f, "layout field {field}: {reason}"),
            Self::Value { field, cause } => write!(f, "layout field {field}: {cause}"),
            Self::Unadmitted { field, reason } => write!(f, "layout field {field}: {reason}"),
            Self::Access(error) => error.fmt(f),
            Self::Storage(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for LayoutTermError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Value { cause, .. } => Some(cause),
            Self::Access(error) => Some(error),
            Self::Storage(error) => Some(error),
            _ => None,
        }
    }
}

thin_rust_error::variant_from!(LayoutTermError { Access(AccessError), Storage(StorageError) });

/// The RDF form of one bound field.
#[derive(Clone, Copy, Debug)]
enum Form {
    Integer(XsdDatatype),
    Decimal { exponent: i8 },
    Boolean,
    Binary(XsdDatatype),
    Text,
    Iri,
}

#[derive(Debug)]
struct Bound<'a> {
    name: &'static str,
    id: u32,
    layout: &'a Layout,
    field: FieldRef,
    kind: Kind,
    form: Form,
    entries: &'a [EntrySpec],
    table: &'a [Vec<u8>],
}

/// Resource fields assigned to the fields of one layout.
#[derive(Debug)]
pub struct LayoutBinding<'a> {
    fields: Vec<Bound<'a>>,
}

/// The inclusive integer range of a field kind.
fn kind_range(kind: Kind) -> Option<(i128, i128)> {
    let bits = match kind {
        Kind::Unsigned { bits } => return Some((0, (1_i128 << bits) - 1)),
        Kind::Signed { bits } => bits,
        _ => return None,
    };
    let half = 1_i128 << (bits - 1);
    Some((-half, half - 1))
}

fn binding_form(
    name: &'static str,
    kind: Kind,
    value: ValueKind<'_>,
    entries: &[EntrySpec],
    table: &[Vec<u8>],
) -> Result<Form, LayoutTermError> {
    let refuse = |reason| LayoutTermError::Binding {
        field: name,
        reason,
    };
    let datatype = match value {
        ValueKind::Literal { datatype, .. } => Some(datatype),
        ValueKind::Reference { .. } => None,
        _ => return Err(refuse("a layout field maps to a literal or IRI reference")),
    };
    if datatype.is_some_and(|datatype| matches!(datatype, XsdDatatype::Float | XsdDatatype::Double))
    {
        return Err(refuse(
            "floating-point values are outside the fixed-layout domain; use a scaled integer",
        ));
    }
    Ok(match (kind, datatype) {
        (Kind::Unsigned { .. } | Kind::Signed { .. }, Some(datatype)) => {
            let (Some((low, high)), Some((min, max))) =
                (kind_range(kind), datatype.integer_range())
            else {
                return Err(refuse("an integer field maps to an integer datatype"));
            };
            if low < min || high > max {
                return Err(refuse(
                    "the datatype's value space does not hold every stored integer",
                ));
            }
            Form::Integer(datatype)
        }
        (Kind::Scaled { exponent, .. }, Some(XsdDatatype::Decimal)) => Form::Decimal { exponent },
        (Kind::Boolean, Some(XsdDatatype::Boolean)) => Form::Boolean,
        (
            Kind::Bytes { .. },
            Some(datatype @ (XsdDatatype::HexBinary | XsdDatatype::Base64Binary)),
        ) => Form::Binary(datatype),
        (Kind::Reference { .. }, Some(XsdDatatype::String)) => {
            if table.iter().any(|value| {
                core::str::from_utf8(value).map_or(true, |text| {
                    purrdf_xsd::simple::read_xml_string(text).is_err()
                })
            }) {
                return Err(refuse("every table value is XML-character text"));
            }
            Form::Text
        }
        (Kind::Enum { .. }, None) => {
            if entries
                .iter()
                .any(|entry| !matches!(purrdf_iri::is_absolute(&entry.name), Ok(true)))
            {
                return Err(refuse("every enum entry name is an absolute IRI"));
            }
            Form::Iri
        }
        _ => {
            return Err(refuse(
                "the layout kind has no RDF form for this representation",
            ));
        }
    })
}

impl<'a> LayoutBinding<'a> {
    /// Assign resource fields, by name, to layout fields, by identifier.
    ///
    /// A field governed by a presence map binds to an optional resource
    /// field; every other field binds to a scalar resource field.
    ///
    /// # Errors
    /// Refuses an unknown resource or layout field, a repeated assignment, a
    /// cardinality that does not match the presence map, a floating-point
    /// datatype, an integer datatype that cannot hold every stored value, enum
    /// entry names that are not absolute IRIs, table values that are not
    /// UTF-8 and any other kind without an RDF form for the representation.
    pub fn new(
        mapping: &Mapping<'_>,
        layout: &'a Layout,
        assignments: &[(&'static str, u32)],
    ) -> Result<Self, LayoutTermError> {
        let mut fields = Vec::new();
        Memory::new(&mut Resident).reserve(&mut fields, assignments.len())?;
        for (position, (name, id)) in assignments.iter().enumerate() {
            let refuse = |reason| LayoutTermError::Binding {
                field: name,
                reason,
            };
            if assignments[..position]
                .iter()
                .any(|(other, other_id)| other == name || other_id == id)
            {
                return Err(refuse("each resource and layout field is assigned once"));
            }
            let (_, declared) = mapping
                .field(name)
                .map_err(|_| refuse("the mapping declares no such field"))?;
            let field = layout.field(*id)?;
            let info = layout.describe(field)?;
            if info.kind == Kind::Presence {
                return Err(refuse("a presence map follows its governed field"));
            }
            let expected = if info.presence.is_some() {
                Cardinality::Optional
            } else {
                Cardinality::Scalar
            };
            if declared.cardinality != expected {
                return Err(refuse(
                    "a governed field is optional and every other field is a scalar",
                ));
            }
            let form = binding_form(name, info.kind, declared.value, info.entries, info.table)?;
            fields.push(Bound {
                name,
                id: *id,
                layout,
                field,
                kind: info.kind,
                form,
                entries: info.entries,
                table: info.table,
            });
        }
        Ok(Self { fields })
    }

    fn bound(&self, name: &'static str) -> Result<&Bound<'a>, LayoutTermError> {
        self.fields
            .iter()
            .find(|bound| bound.name == name)
            .ok_or(LayoutTermError::Binding {
                field: name,
                reason: "the binding assigns no such field",
            })
    }

    /// Read one element as its canonical term. An absent element is `None`.
    ///
    /// # Errors
    /// Returns an unassigned field, the image's access refusal or a storage
    /// refusal.
    pub fn read<B: AsRef<[u8]>>(
        &self,
        image: &StateImage<B>,
        field: &'static str,
        index: u64,
    ) -> Result<Option<TermValue>, LayoutTermError> {
        let bound = self.bound(field)?;
        let Some(value) = image.read(bound.field, index)? else {
            return Ok(None);
        };
        bound.term(value).map(Some)
    }

    /// Write one element from a term. `None` marks a governed element absent.
    ///
    /// # Errors
    /// Returns an unassigned field, a term outside the field's representation,
    /// a noncanonical lexical form under [`TermFidelity::Exact`], a decimal
    /// that the field's exponent cannot represent exactly, an IRI or text that
    /// is not in the dictionary or table, or the image's write refusal. A
    /// refusal changes no byte of the image.
    pub fn write<B: AsRef<[u8]> + AsMut<[u8]>>(
        &self,
        image: &mut StateImage<B>,
        field: &'static str,
        index: u64,
        term: Option<&TermValue>,
        fidelity: TermFidelity,
    ) -> Result<(), LayoutTermError> {
        let bound = self.bound(field)?;
        let Some(term) = term else {
            image.write(bound.field, index, None)?;
            return Ok(());
        };
        let mut scratch = Vec::new();
        let value = bound.value(term, fidelity, &mut scratch)?;
        image.write(bound.field, index, Some(value))?;
        Ok(())
    }
}

impl Bound<'_> {
    const fn value_error(&self, cause: ValueError) -> LayoutTermError {
        LayoutTermError::Value {
            field: self.name,
            cause,
        }
    }

    fn unadmitted(&self, reason: &'static str) -> LayoutTermError {
        LayoutTermError::Unadmitted {
            field: self.name,
            reason,
        }
    }

    /// The canonical term of a stored value.
    fn term(&self, value: Value<'_>) -> Result<TermValue, LayoutTermError> {
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        let (lexical, datatype) = match (self.form, value) {
            (Form::Iri, Value::Enum(code)) => {
                let entry = self
                    .entries
                    .iter()
                    .find(|entry| entry.code == code)
                    .ok_or_else(|| self.unadmitted("the stored code has no entry"))?;
                return Ok(TermValue::Iri(memory.string(&entry.name)?));
            }
            (Form::Text, Value::Reference(position)) => {
                let bytes = usize::try_from(position)
                    .ok()
                    .and_then(|position| self.table.get(position))
                    .ok_or_else(|| self.unadmitted("the stored reference is past the table"))?;
                let text = core::str::from_utf8(bytes)
                    .map_err(|_| self.unadmitted("the referenced value is not UTF-8"))?;
                (memory.string(text)?, XsdDatatype::String)
            }
            (Form::Decimal { exponent }, Value::Scaled(count)) => (
                decimal_text(count, exponent, &mut memory)
                    .map_err(|cause| self.value_error(cause))?,
                XsdDatatype::Decimal,
            ),
            (Form::Integer(datatype), Value::Unsigned(value)) => (
                scalar_text(&Scalar::Unsigned(u128::from(value)), datatype, &mut memory)
                    .map_err(|cause| self.value_error(cause))?,
                datatype,
            ),
            (Form::Integer(datatype), Value::Signed(value)) => (
                scalar_text(&Scalar::Signed(i128::from(value)), datatype, &mut memory)
                    .map_err(|cause| self.value_error(cause))?,
                datatype,
            ),
            (Form::Boolean, Value::Boolean(value)) => (
                scalar_text(&Scalar::Bool(value), XsdDatatype::Boolean, &mut memory)
                    .map_err(|cause| self.value_error(cause))?,
                XsdDatatype::Boolean,
            ),
            (Form::Binary(datatype), Value::Bytes(bytes)) => (
                scalar_text(&Scalar::Bytes(Cow::Borrowed(bytes)), datatype, &mut memory)
                    .map_err(|cause| self.value_error(cause))?,
                datatype,
            ),
            _ => return Err(self.value_error(ValueError::Representation)),
        };
        Ok(TermValue::Literal {
            lexical_form: lexical,
            datatype: text(datatype.iri())?,
            language: None,
            direction: None,
        })
    }

    /// The stored value of a term. Binary values are decoded into `scratch`.
    fn value<'s>(
        &self,
        term: &TermValue,
        fidelity: TermFidelity,
        scratch: &'s mut Vec<u8>,
    ) -> Result<Value<'s>, LayoutTermError> {
        if matches!(self.form, Form::Iri) {
            let TermValue::Iri(iri) = term else {
                return Err(self.value_error(ValueError::Representation));
            };
            let entry = self
                .entries
                .iter()
                .find(|entry| entry.name == *iri)
                .ok_or_else(|| self.unadmitted("the IRI is not an entry of the dictionary"))?;
            return Ok(Value::Enum(entry.code));
        }
        let TermValue::Literal {
            lexical_form,
            datatype,
            language: None,
            direction: None,
        } = term
        else {
            return Err(self.value_error(ValueError::Representation));
        };
        let expected = match self.form {
            Form::Integer(datatype) | Form::Binary(datatype) => datatype,
            Form::Decimal { .. } => XsdDatatype::Decimal,
            Form::Boolean => XsdDatatype::Boolean,
            Form::Text | Form::Iri => XsdDatatype::String,
        };
        if datatype != expected.iri() {
            return Err(self.value_error(ValueError::Representation));
        }
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        if let Form::Decimal { exponent } = self.form {
            match purrdf_xsd::value::try_parse_with_memory(
                lexical_form,
                expected,
                false,
                &mut memory,
            )? {
                ParsedValue::Value(XsdValue::Decimal(_)) => {}
                ParsedValue::Value(_) => return Err(self.value_error(ValueError::Representation)),
                ParsedValue::Invalid(code) => return Err(self.value_error(ValueError::Xsd(code))),
            }
            // Exact fidelity admits only the canonical spelling, which is checked
            // on the lexical form itself, so no rendering storage is needed.
            if fidelity == TermFidelity::Exact && !is_canonical_decimal(lexical_form) {
                return Err(self.value_error(ValueError::LexicalIdentity));
            }
            let count = decimal_count(lexical_form, exponent).ok_or_else(|| {
                self.unadmitted("the decimal is not a whole count of the field's unit")
            })?;
            return Ok(Value::Scaled(count));
        }
        let shape = match self.form {
            Form::Integer(_) if matches!(self.kind, Kind::Unsigned { .. }) => Shape::Unsigned(64),
            Form::Integer(_) => Shape::Signed(64),
            Form::Boolean => Shape::Bool,
            Form::Binary(_) => Shape::Bytes,
            _ => Shape::Text,
        };
        let scalar = if matches!(self.form, Form::Text) {
            validate_string(lexical_form).map_err(|cause| self.value_error(cause))?;
            Scalar::Text(Cow::Borrowed(lexical_form.as_str()))
        } else {
            parse_scalar(lexical_form, expected, shape).map_err(|cause| self.value_error(cause))?
        };
        if fidelity == TermFidelity::Exact
            && !matches!(self.form, Form::Text)
            && scalar_text(&scalar, expected, &mut memory)
                .map_err(|cause| self.value_error(cause))?
                != *lexical_form
        {
            return Err(self.value_error(ValueError::LexicalIdentity));
        }
        let field = match self.kind {
            Kind::Unsigned { .. } | Kind::Signed { .. } => self.integer(&scalar)?,
            _ => None,
        };
        Ok(match (field, scalar) {
            (Some(value), _) => value,
            (None, Scalar::Bool(value)) => Value::Boolean(value),
            (None, Scalar::Bytes(bytes)) => {
                match bytes {
                    Cow::Owned(decoded) => *scratch = decoded,
                    Cow::Borrowed(decoded) => {
                        memory.reserve(scratch, decoded.len())?;
                        scratch.extend_from_slice(decoded);
                    }
                }
                Value::Bytes(scratch)
            }
            (None, Scalar::Text(text)) => {
                // The layout's compiled index returns the table position of the
                // value, found by binary search rather than a scan of the table.
                let position = self
                    .layout
                    .table_position(self.field, text.as_bytes())
                    .map_err(|_| self.unadmitted("the text is not a value of the table"))?
                    .ok_or_else(|| self.unadmitted("the text is not a value of the table"))?;
                Value::Reference(position)
            }
            _ => return Err(self.value_error(ValueError::Representation)),
        })
    }

    /// The integer of a parsed scalar in the field's kind. The layout write
    /// refuses a value outside the field's width.
    fn integer(&self, scalar: &Scalar<'_>) -> Result<Option<Value<'static>>, LayoutTermError> {
        let wide = match scalar {
            Scalar::Unsigned(value) => i128::try_from(*value).ok(),
            Scalar::Signed(value) => Some(*value),
            _ => None,
        };
        let Some(wide) = wide else {
            return Err(self.value_error(ValueError::Representation));
        };
        let bits = match self.kind {
            Kind::Unsigned { bits } | Kind::Signed { bits } => bits,
            _ => 64,
        };
        let overflow = || {
            LayoutTermError::Access(AccessError::Overflow {
                field: self.id,
                value: wide,
                bits,
            })
        };
        Ok(Some(match self.kind {
            Kind::Unsigned { .. } => Value::Unsigned(u64::try_from(wide).map_err(|_| overflow())?),
            _ => Value::Signed(i64::try_from(wide).map_err(|_| overflow())?),
        }))
    }
}

/// The canonical `xsd:decimal` spelling of `count * 10^exponent`, reserved
/// through `memory`. Zero is `0`, a fraction has no trailing zeros, and a
/// whole number has no leading zeros.
fn decimal_text(
    count: i128,
    exponent: i8,
    memory: &mut Memory<'_, Resident>,
) -> Result<String, ValueError> {
    let digits = memory.format(&count.unsigned_abs())?;
    if count == 0 {
        let mut zero = String::new();
        memory.reserve_string(&mut zero, 1)?;
        zero.push('0');
        return Ok(zero);
    }
    let scale = usize::from(exponent.unsigned_abs());
    let mut spelled = String::new();
    memory.reserve_string(&mut spelled, digits.len() + scale + 3)?;
    if count < 0 {
        spelled.push('-');
    }
    if exponent >= 0 {
        spelled.push_str(&digits);
        spelled.extend(core::iter::repeat_n('0', scale));
        return Ok(spelled);
    }
    let (whole, fraction) = if digits.len() > scale {
        digits.split_at(digits.len() - scale)
    } else {
        ("", digits.as_str())
    };
    spelled.push_str(if whole.is_empty() { "0" } else { whole });
    let fraction_zeros = scale.saturating_sub(digits.len());
    let mut fraction_digits = String::new();
    memory.reserve_string(&mut fraction_digits, fraction_zeros + fraction.len())?;
    fraction_digits.extend(core::iter::repeat_n('0', fraction_zeros));
    fraction_digits.push_str(fraction);
    let kept = fraction_digits.trim_end_matches('0');
    if !kept.is_empty() {
        spelled.push('.');
        spelled.push_str(kept);
    }
    Ok(spelled)
}

/// Whether a lexical `xsd:decimal` is in canonical form: an optional minus
/// sign, a whole part with no leading zero, and a fraction, if present, with
/// at least one digit and no trailing zero. Negative zero is not canonical.
fn is_canonical_decimal(lexical: &str) -> bool {
    let unsigned = match lexical.strip_prefix('-') {
        Some("0") => return false,
        Some(rest) => rest,
        None => lexical,
    };
    let (whole, fraction) = match unsigned.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (unsigned, None),
    };
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    let whole_ok = digits(whole) && (whole == "0" || !whole.starts_with('0'));
    let fraction_ok = fraction.is_none_or(|fraction| digits(fraction) && !fraction.ends_with('0'));
    whole_ok && fraction_ok
}

/// The whole count of `10^exponent` units in a canonical decimal spelling,
/// or `None` when it is fractional or the count is outside 128 bits.
///
/// The scale is applied to the digits before they are narrowed, so a value
/// whose spelling is wider than 128 bits still has a count that fits, and a
/// zero has the count zero at every exponent.
fn decimal_count(lexical: &str, exponent: i8) -> Option<i128> {
    let (negative, unsigned) = match lexical.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, lexical.strip_prefix('+').unwrap_or(lexical)),
    };
    let (whole, fraction) = unsigned.split_once('.').unwrap_or((unsigned, ""));
    let fraction = fraction.trim_end_matches('0');
    // The digits are walked in place: a spelling of any length costs no scratch.
    let all = whole.as_bytes().iter().chain(fraction.as_bytes());
    let leading = all.clone().take_while(|digit| **digit == b'0').count();
    let length = whole.len() + fraction.len() - leading;
    if length == 0 {
        return Some(0);
    }
    let digits = all.skip(leading);
    if !digits.clone().all(u8::is_ascii_digit) {
        return None;
    }
    // value = digits * 10^-fraction_len; count = value * 10^-exponent.
    let shift = -i64::try_from(fraction.len()).ok()? - i64::from(exponent);
    let (kept, zeros) = if shift >= 0 {
        (length, usize::try_from(shift).ok()?)
    } else {
        let dropped = usize::try_from(-shift).ok()?;
        let keep = length.checked_sub(dropped)?;
        if digits.clone().skip(keep).any(|digit| *digit != b'0') {
            return None;
        }
        (keep, 0)
    };
    // i128 holds 39 decimal digits at most.
    if kept.checked_add(zeros)? > 39 {
        return None;
    }
    let mut magnitude: i128 = 0;
    for digit in digits.take(kept) {
        magnitude = magnitude
            .checked_mul(10)?
            .checked_add(i128::from(digit - b'0'))?;
    }
    for _ in 0..zeros {
        magnitude = magnitude.checked_mul(10)?;
    }
    Some(if negative { -magnitude } else { magnitude })
}
