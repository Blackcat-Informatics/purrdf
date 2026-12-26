// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::borrow::Cow;

use purrdf_lex::allocation::{Memory, Resident};

use crate::{
    Compound, Decode, Describe, Description, Encode, Event, ModelError, ModelPath, ReadHint,
    Scalar, Shape, ValueReader, ValueWriter,
};

fn scalar<'de, T: Describe>(
    path: &ModelPath<'_>,
    reader: &mut dyn ValueReader<'de>,
    expected: &'static str,
) -> Result<Scalar<'de>, ModelError> {
    match reader.read(path, ReadHint::Value(T::describe().shape))? {
        Some(Event::Scalar(value)) => Ok(value),
        _ => Err(ModelError::mismatch(path, expected)),
    }
}

#[derive(Debug)]
enum IntegerRange<C> {
    Signed { value: i128, cause: C },
    Unsigned { value: u128, cause: C },
}

impl<C> IntegerRange<C> {
    const fn cause(&self) -> &C {
        match self {
            Self::Signed { cause, .. } | Self::Unsigned { cause, .. } => cause,
        }
    }
}

impl<C: std::fmt::Display> std::fmt::Display for IntegerRange<C> {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.cause().fmt(out)
    }
}

impl<C: std::error::Error + 'static> std::error::Error for IntegerRange<C> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.cause())
    }
}

impl<C: thin_rust_error::StructuredError> thin_rust_error::StructuredError for IntegerRange<C> {
    thin_rust_error::error_visit! {
        Signed { value, cause } => "model-integer-signed" { "value" => Signed(*value), "cause" => Cause(cause) },
        Unsigned { value, cause } => "model-integer-unsigned" { "value" => Unsigned(*value), "cause" => Cause(cause) },
    }
}

fn integer<T>(
    path: &ModelPath<'_>,
    value: &Scalar<'_>,
    expected: &'static str,
) -> Result<T, ModelError>
where
    T: TryFrom<i128> + TryFrom<u128>,
    <T as TryFrom<i128>>::Error: thin_rust_error::NativeError + 'static,
    <T as TryFrom<u128>>::Error: thin_rust_error::NativeError + 'static,
{
    match value {
        Scalar::Signed(value) => T::try_from(*value).map_err(|cause| {
            ModelError::malformed(
                path,
                expected,
                IntegerRange::Signed {
                    value: *value,
                    cause,
                },
            )
        }),
        Scalar::Unsigned(value) => T::try_from(*value).map_err(|cause| {
            ModelError::malformed(
                path,
                expected,
                IntegerRange::Unsigned {
                    value: *value,
                    cause,
                },
            )
        }),
        _ => Err(ModelError::mismatch(path, expected)),
    }
}

macro_rules! integers {
    ($kind:ident, $wide:ty; $($int:ty),+ $(,)?) => {$(
        impl Describe for $int {
            fn describe() -> Description {
                Description { name: None, shape: Shape::$kind(<$int>::BITS) }
            }
        }
        impl Encode for $int {
            fn encode(&self, path: &ModelPath<'_>, writer: &mut dyn ValueWriter) -> Result<(), ModelError> {
                writer.write(path, Event::Scalar(Scalar::$kind(<$wide>::from(*self))))
            }
        }
        impl<'de> Decode<'de> for $int {
            fn decode(path: &ModelPath<'_>, reader: &mut dyn ValueReader<'de>) -> Result<Self, ModelError> {
                let expected = stringify!($int);
                integer(path, &scalar::<Self>(path, reader, expected)?, expected)
            }
        }
    )+};
}

integers!(Signed, i128; i8, i16, i32, i64, i128);
integers!(Unsigned, u128; u8, u16, u32, u64, u128);

/// Pointer-sized integers use the 64-bit model width on every target, so a
/// description and its encoded values do not depend on the platform. A value
/// outside the decoding platform's range is refused.
macro_rules! pointer_sized {
    ($($int:ty => $kind:ident, $fixed:ty, $wide:ty);+ $(;)?) => {$(
        impl Describe for $int {
            fn describe() -> Description {
                Description { name: None, shape: Shape::$kind(<$fixed>::BITS) }
            }
        }
        impl Encode for $int {
            fn encode(&self, path: &ModelPath<'_>, writer: &mut dyn ValueWriter) -> Result<(), ModelError> {
                let value = <$fixed>::try_from(*self)
                    .map_err(|cause| ModelError::malformed(path, stringify!($int), cause))?;
                writer.write(path, Event::Scalar(Scalar::$kind(<$wide>::from(value))))
            }
        }
        impl<'de> Decode<'de> for $int {
            fn decode(path: &ModelPath<'_>, reader: &mut dyn ValueReader<'de>) -> Result<Self, ModelError> {
                let expected = stringify!($int);
                integer(path, &scalar::<Self>(path, reader, expected)?, expected)
            }
        }
    )+};
}

pointer_sized!(usize => Unsigned, u64, u128; isize => Signed, i64, i128);

macro_rules! scalar_mapping {
    ($($ty:ty => $kind:ident),+ $(,)?) => {$(
        impl Describe for $ty {
            fn describe() -> Description {
                Description { name: None, shape: Shape::$kind }
            }
        }
        impl Encode for $ty {
            fn encode(&self, path: &ModelPath<'_>, writer: &mut dyn ValueWriter) -> Result<(), ModelError> {
                writer.write(path, Event::Scalar(Scalar::$kind(*self)))
            }
        }
        impl<'de> Decode<'de> for $ty {
            fn decode(path: &ModelPath<'_>, reader: &mut dyn ValueReader<'de>) -> Result<Self, ModelError> {
                let expected = stringify!($ty);
                match scalar::<Self>(path, reader, expected)? {
                    Scalar::$kind(value) => Ok(value),
                    _ => Err(ModelError::mismatch(path, expected)),
                }
            }
        }
    )+};
}

scalar_mapping!(bool => Bool, char => Char, f32 => Float32, f64 => Float64);

impl Describe for () {
    fn describe() -> Description {
        Description {
            name: None,
            shape: Shape::Unit,
        }
    }
}

impl Encode for () {
    fn encode(&self, path: &ModelPath<'_>, writer: &mut dyn ValueWriter) -> Result<(), ModelError> {
        writer.write(path, Event::Scalar(Scalar::Unit))
    }
}

impl<'de> Decode<'de> for () {
    fn decode(path: &ModelPath<'_>, reader: &mut dyn ValueReader<'de>) -> Result<Self, ModelError> {
        match scalar::<Self>(path, reader, "unit")? {
            Scalar::Unit => Ok(()),
            _ => Err(ModelError::mismatch(path, "unit")),
        }
    }
}

macro_rules! borrowed_mapping {
    ($ty:ty, $kind:ident, $label:literal, $borrowed_label:literal) => {
        impl Describe for &$ty {
            fn describe() -> Description {
                Description {
                    name: None,
                    shape: Shape::$kind,
                }
            }
        }
        impl Encode for &$ty {
            fn encode(
                &self,
                path: &ModelPath<'_>,
                writer: &mut dyn ValueWriter,
            ) -> Result<(), ModelError> {
                writer.write(path, Event::Scalar(Scalar::$kind(Cow::Borrowed(*self))))
            }
        }
        impl<'de: 'value, 'value> Decode<'de> for &'value $ty {
            fn decode(
                path: &ModelPath<'_>,
                reader: &mut dyn ValueReader<'de>,
            ) -> Result<Self, ModelError> {
                match scalar::<Self>(path, reader, $borrowed_label)? {
                    Scalar::$kind(Cow::Borrowed(value)) => Ok(value),
                    _ => Err(ModelError::mismatch(path, $borrowed_label)),
                }
            }
        }
        impl Describe for Cow<'_, $ty> {
            fn describe() -> Description {
                <&$ty>::describe()
            }
        }
        impl Encode for Cow<'_, $ty> {
            fn encode(
                &self,
                path: &ModelPath<'_>,
                writer: &mut dyn ValueWriter,
            ) -> Result<(), ModelError> {
                self.as_ref().encode(path, writer)
            }
        }
        impl<'de: 'value, 'value> Decode<'de> for Cow<'value, $ty> {
            fn decode(
                path: &ModelPath<'_>,
                reader: &mut dyn ValueReader<'de>,
            ) -> Result<Self, ModelError> {
                match scalar::<Self>(path, reader, $label)? {
                    Scalar::$kind(value) => Ok(value),
                    _ => Err(ModelError::mismatch(path, $label)),
                }
            }
        }
    };
}

borrowed_mapping!(str, Text, "text", "borrowed text");
borrowed_mapping!([u8], Bytes, "bytes", "borrowed bytes");

/// An owned binary scalar, distinct from a sequence of integer octets.
/// Decoding takes ownership of transformed bytes and copies borrowed bytes once.
#[derive(Clone, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub struct Bytes(pub Vec<u8>);

impl Describe for Bytes {
    fn describe() -> Description {
        <&[u8]>::describe()
    }
}

impl Encode for Bytes {
    fn encode(&self, path: &ModelPath<'_>, writer: &mut dyn ValueWriter) -> Result<(), ModelError> {
        self.0.as_slice().encode(path, writer)
    }
}

impl<'de> Decode<'de> for Bytes {
    fn decode(path: &ModelPath<'_>, reader: &mut dyn ValueReader<'de>) -> Result<Self, ModelError> {
        match Cow::<[u8]>::decode(path, reader)? {
            Cow::Owned(bytes) => Ok(Self(bytes)),
            Cow::Borrowed(source) => {
                let mut bytes = Vec::new();
                Memory::new(&mut Resident)
                    .reserve(&mut bytes, source.len())
                    .map_err(|cause| ModelError::storage(path, cause))?;
                bytes.extend_from_slice(source);
                Ok(Self(bytes))
            }
        }
    }
}

impl Describe for String {
    fn describe() -> Description {
        <&str>::describe()
    }
}

impl Encode for String {
    fn encode(&self, path: &ModelPath<'_>, writer: &mut dyn ValueWriter) -> Result<(), ModelError> {
        self.as_str().encode(path, writer)
    }
}

impl<'de> Decode<'de> for String {
    fn decode(path: &ModelPath<'_>, reader: &mut dyn ValueReader<'de>) -> Result<Self, ModelError> {
        match Cow::<str>::decode(path, reader)? {
            Cow::Owned(value) => Ok(value),
            Cow::Borrowed(value) => {
                let mut admission = Resident;
                Memory::new(&mut admission)
                    .string(value)
                    .map_err(|cause| ModelError::storage(path, cause))
            }
        }
    }
}

impl<T: Describe> Describe for Option<T> {
    fn describe() -> Description {
        Description {
            name: None,
            shape: Shape::Option(T::describe),
        }
    }
}

impl<T: Encode> Encode for Option<T> {
    fn encode(&self, path: &ModelPath<'_>, writer: &mut dyn ValueWriter) -> Result<(), ModelError> {
        let Some(value) = self else {
            return writer.write(path, Event::Scalar(Scalar::None));
        };
        writer.write(
            path,
            Event::Begin {
                kind: Compound::Some,
                members: Some(1),
            },
        )?;
        value.encode(path, writer)?;
        writer.write(path, Event::End)
    }
}

impl<'de, T: Decode<'de> + Describe> Decode<'de> for Option<T> {
    fn decode(path: &ModelPath<'_>, reader: &mut dyn ValueReader<'de>) -> Result<Self, ModelError> {
        match reader.read(path, ReadHint::Value(Self::describe().shape))? {
            Some(Event::Scalar(Scalar::None)) => Ok(None),
            Some(Event::Begin {
                kind: Compound::Some,
                members: None | Some(1),
            }) => {
                let value = T::decode(path, reader)?;
                match reader.read(path, ReadHint::End)? {
                    Some(Event::End) => Ok(Some(value)),
                    _ => Err(ModelError::mismatch(path, "end of option")),
                }
            }
            _ => Err(ModelError::mismatch(path, "option")),
        }
    }
}

impl<T: Describe> Describe for Vec<T> {
    fn describe() -> Description {
        Description {
            name: None,
            shape: Shape::Sequence(T::describe),
        }
    }
}

impl<T: Encode> Encode for Vec<T> {
    fn encode(&self, path: &ModelPath<'_>, writer: &mut dyn ValueWriter) -> Result<(), ModelError> {
        writer.write(
            path,
            Event::Begin {
                kind: Compound::Sequence,
                members: Some(self.len()),
            },
        )?;
        for (index, value) in self.iter().enumerate() {
            value.encode(&path.index(index), writer)?;
        }
        writer.write(path, Event::End)
    }
}

impl<'de, T: Decode<'de> + Describe> Decode<'de> for Vec<T> {
    fn decode(path: &ModelPath<'_>, reader: &mut dyn ValueReader<'de>) -> Result<Self, ModelError> {
        let Some(Event::Begin {
            kind: Compound::Sequence,
            members,
        }) = reader.read(path, ReadHint::Value(Self::describe().shape))?
        else {
            return Err(ModelError::mismatch(path, "sequence"));
        };
        let mut admission = Resident;
        let mut memory = Memory::new(&mut admission);
        let mut values = Self::new();
        loop {
            let at = path.index(values.len());
            let read = reader.read(&at, ReadHint::Value(T::describe().shape))?;
            match read {
                Some(Event::End) => {
                    ModelError::check_count(&at, "sequence member", members, values.len())?;
                    return Ok(values);
                }
                None => {
                    return Err(ModelError::mismatch(&at, "sequence member"));
                }
                Some(event) => {
                    if members == Some(values.len()) {
                        return Err(ModelError::detailed(
                            &at,
                            "end of sequence",
                            crate::Detail::Excess {
                                declared: values.len(),
                            },
                        ));
                    }
                    let value = crate::record::decode_from_event(
                        event,
                        &at,
                        reader,
                        "consumed sequence member",
                        T::decode,
                    )?;
                    memory
                        .push(&mut values, value)
                        .map_err(|cause| ModelError::storage(&at, cause))?;
                }
            }
        }
    }
}
