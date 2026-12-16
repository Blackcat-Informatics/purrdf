// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::borrow::Cow;

use purrdf_core::{GraphSelector, TermValue};
use purrdf_lex::allocation::{Memory, Resident};
use purrdf_model::{
    Decode, Encode, Event, ModelError, ModelPath, ReadHint, Scalar, Shape, ValueReader, ValueWriter,
};
use purrdf_xsd::{XsdDatatype, XsdValue, value::ParsedValue};

use super::{ResourceTerm, ValueError, ValueKind, text};

/// A neutral scalar model represented by an exact canonical XSD literal.
/// Its document description and events are the wrapped scalar's own, so
/// codecs and the RDF mapping see the same scalar shape.
///
/// The neutral shape must be text, character, Boolean, integer, float, or
/// bytes, and it must agree with the declared XSD datatype family.
///
/// Noncanonical lexical forms and language or direction metadata require a
/// native [TermValue] field instead. The datatype is supplied by the mapping.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelLiteral<T>(pub T);

impl<T: Encode + for<'de> Decode<'de>> ResourceTerm for ModelLiteral<T> {
    fn from_term(
        term: TermValue,
        kind: ValueKind<'_>,
        _: &GraphSelector,
    ) -> Result<Self, ValueError> {
        let ValueKind::Literal { datatype, describe } = kind else {
            return Err(ValueError::Representation);
        };
        let TermValue::Literal {
            lexical_form,
            datatype: actual,
            language: None,
            direction: None,
        } = term
        else {
            return Err(ValueError::Representation);
        };
        if actual != datatype.iri() {
            return Err(ValueError::Representation);
        }
        let shape = describe().shape;
        let scalar = if datatype == XsdDatatype::String && matches!(shape, Shape::Text) {
            validate_string(&lexical_form)?;
            Scalar::Text(Cow::Owned(lexical_form))
        } else {
            let scalar = parse_scalar(&lexical_form, datatype, shape)?;
            let mut resident = Resident;
            let mut memory = Memory::new(&mut resident);
            if scalar_text(&scalar, datatype, &mut memory)? != lexical_form {
                return Err(ValueError::LexicalIdentity);
            }
            scalar
        };
        let path = ModelPath::root();
        let mut reader = LiteralReader(Some(scalar));
        let result = T::decode(&path, &mut reader)?;
        if reader.0.is_some() {
            return Err(ValueError::Representation);
        }
        Ok(Self(result))
    }

    fn to_term(
        &self,
        kind: ValueKind<'_>,
        _: &GraphSelector,
    ) -> Result<Cow<'_, TermValue>, ValueError> {
        encoded_term(&self.0, kind).map(Cow::Owned)
    }
}

macro_rules! literal_terms {
    ($($ty:ty),+) => {$(
        impl ResourceTerm for $ty {
            fn from_term(term: TermValue, kind: ValueKind<'_>, graph: &GraphSelector) -> Result<Self, ValueError> {
                ModelLiteral::<Self>::from_term(term, kind, graph).map(|literal| literal.0)
            }
            fn to_term(&self, kind: ValueKind<'_>, _: &GraphSelector) -> Result<Cow<'_, TermValue>, ValueError> {
                encoded_term(self, kind).map(Cow::Owned)
            }
        }
    )+};
}

literal_terms!(
    String,
    char,
    bool,
    i8,
    i16,
    i32,
    i64,
    i128,
    isize,
    u8,
    u16,
    u32,
    u64,
    u128,
    usize,
    f32,
    f64,
    purrdf_model::Bytes
);

fn encoded_term(value: &impl Encode, kind: ValueKind<'_>) -> Result<TermValue, ValueError> {
    let ValueKind::Literal { datatype, describe } = kind else {
        return Err(ValueError::Representation);
    };
    let path = ModelPath::root();
    let mut writer = LiteralWriter {
        datatype,
        shape: describe().shape,
        term: None,
    };
    value.encode(&path, &mut writer)?;
    writer.finish(&path)?;
    writer.term.ok_or(ValueError::Representation)
}

pub(super) fn parse_scalar(
    lexical: &str,
    datatype: XsdDatatype,
    shape: Shape,
) -> Result<Scalar<'static>, ValueError> {
    let mut resident = Resident;
    let mut memory = Memory::new(&mut resident);
    let value =
        match purrdf_xsd::value::try_parse_with_memory(lexical, datatype, false, &mut memory)? {
            ParsedValue::Value(value) => value,
            ParsedValue::Invalid(code) => return Err(ValueError::Xsd(code)),
        };
    let result = match (value, shape) {
        (XsdValue::String(value), Shape::Text) => Scalar::Text(Cow::Owned(value)),
        (XsdValue::String(value), Shape::Char) => {
            let mut chars = value.chars();
            match (chars.next(), chars.next()) {
                (Some(value), None) => Scalar::Char(value),
                _ => return Err(ValueError::Representation),
            }
        }
        (XsdValue::Boolean(value), Shape::Bool) => Scalar::Bool(value),
        (XsdValue::Integer { value, .. }, Shape::Signed(_)) => {
            Scalar::Signed(value.to_i128().map_err(|_| ValueError::Representation)?)
        }
        (XsdValue::Integer { value, .. }, Shape::Unsigned(_)) => {
            // The magnitude is read from the binary limbs, so a value above
            // i128 keeps its full u128 range and nothing is rendered or
            // allocated. A negative zero is zero; any other negative value is
            // not an unsigned one.
            let operand = value.bigint_operand();
            let magnitude = operand
                .unsigned_abs_u128()
                .ok_or(ValueError::Representation)?;
            if magnitude != 0 && value.is_negative() {
                return Err(ValueError::Representation);
            }
            Scalar::Unsigned(magnitude)
        }
        (XsdValue::Float(value), Shape::Float32) => Scalar::Float32(value),
        (XsdValue::Double(value), Shape::Float64) => Scalar::Float64(value),
        (XsdValue::Binary { bytes, .. }, Shape::Bytes) => Scalar::Bytes(Cow::Owned(bytes)),
        _ => return Err(ValueError::Representation),
    };
    Ok(result)
}

struct LiteralReader(Option<Scalar<'static>>);

impl<'de> ValueReader<'de> for LiteralReader {
    fn read(&mut self, _: &ModelPath<'_>, _: ReadHint) -> Result<Option<Event<'de>>, ModelError> {
        Ok(self.0.take().map(Event::Scalar))
    }
}

struct LiteralWriter {
    datatype: XsdDatatype,
    shape: Shape,
    term: Option<TermValue>,
}

impl ValueWriter for LiteralWriter {
    fn write(&mut self, path: &ModelPath<'_>, event: Event<'_>) -> Result<(), ModelError> {
        let Event::Scalar(scalar) = event else {
            return Err(ModelError::mismatch(path, "one scalar XSD literal model"));
        };
        if self.term.is_some() {
            return Err(ModelError::mismatch(path, "one scalar XSD literal model"));
        }
        self.term = Some(
            write_scalar(self.datatype, self.shape, &scalar)
                .map_err(|error| ModelError::malformed(path, "canonical XSD literal", error))?,
        );
        Ok(())
    }

    fn finish(&mut self, path: &ModelPath<'_>) -> Result<(), ModelError> {
        self.term
            .as_ref()
            .ok_or_else(|| ModelError::mismatch(path, "one scalar XSD literal model"))?;
        Ok(())
    }
}

pub(super) fn validate_string(value: &str) -> Result<(), ValueError> {
    purrdf_xsd::simple::read_xml_string(value)
        .map(|_| ())
        .map_err(|_| ValueError::Xsd(Some(purrdf_xsd::ErrorCode::Forg0001)))
}

fn write_scalar(
    datatype: XsdDatatype,
    shape: Shape,
    scalar: &Scalar<'_>,
) -> Result<TermValue, ValueError> {
    let mut resident = Resident;
    let mut memory = Memory::new(&mut resident);
    let lexical = scalar_text(scalar, datatype, &mut memory)?;
    if datatype == XsdDatatype::String {
        validate_string(&lexical)?;
    }
    // These formatters produce canonical forms over the admitted domain.
    // Restricted integer types and derived strings still need facet validation.
    let canonical = matches!(
        (datatype, shape, scalar),
        (XsdDatatype::String, Shape::Text, Scalar::Text(_))
            | (XsdDatatype::String, Shape::Char, Scalar::Char(_))
            | (XsdDatatype::Integer, Shape::Signed(_), Scalar::Signed(_))
            | (
                XsdDatatype::Integer,
                Shape::Unsigned(_),
                Scalar::Unsigned(_)
            )
            | (XsdDatatype::Boolean, Shape::Bool, Scalar::Bool(_))
            | (
                XsdDatatype::Base64Binary | XsdDatatype::HexBinary,
                Shape::Bytes,
                Scalar::Bytes(_)
            )
    );
    if !canonical {
        let parsed = parse_scalar(&lexical, datatype, shape)?;
        if core::mem::discriminant(scalar) != core::mem::discriminant(&parsed) {
            return Err(ValueError::Representation);
        }
        if scalar_text(&parsed, datatype, &mut memory)? != lexical {
            return Err(ValueError::LexicalIdentity);
        }
    }
    Ok(TermValue::Literal {
        lexical_form: lexical,
        datatype: text(datatype.iri())?,
        language: None,
        direction: None,
    })
}

pub(super) fn scalar_text(
    scalar: &Scalar<'_>,
    datatype: XsdDatatype,
    memory: &mut Memory<'_, Resident>,
) -> Result<String, ValueError> {
    let lexical = match scalar {
        Scalar::Text(text) => memory.string(text)?,
        Scalar::Char(value) => memory.string(value.encode_utf8(&mut [0; 4]))?,
        Scalar::Bool(value) => memory.format(value)?,
        Scalar::Signed(value) => memory.format(value)?,
        Scalar::Unsigned(value) => memory.format(value)?,
        Scalar::Float32(value) => {
            memory.string(purrdf_xsd::numeric::canonical_float_text(*value).as_str())?
        }
        Scalar::Float64(value) => {
            memory.string(purrdf_xsd::numeric::canonical_double_text(*value).as_str())?
        }
        Scalar::Bytes(bytes) if datatype == XsdDatatype::HexBinary => {
            memory.format(&purrdf_hash::hex::Upper(bytes))?
        }
        Scalar::Bytes(bytes) if datatype == XsdDatatype::Base64Binary => {
            memory.format(&purrdf_xsd::binary::Base64(bytes))?
        }
        _ => return Err(ValueError::Representation),
    };
    Ok(lexical)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The unsigned scalar keeps the full u128 range, and a negative integer
    /// is refused rather than wrapped.
    #[test]
    fn an_unsigned_integer_keeps_the_full_u128_range() {
        let top = "170141183460469231731687303715884105728";
        assert!(matches!(
            parse_scalar(top, XsdDatatype::Integer, Shape::Unsigned(128)),
            Ok(Scalar::Unsigned(value)) if value == 1_u128 << 127
        ));
        assert!(parse_scalar("-1", XsdDatatype::Integer, Shape::Unsigned(128)).is_err());
    }
}
