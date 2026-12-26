// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The [`XsdValue`] value type and the [`XsdError`] parse-failure type.
//!
//! `XsdValue` is a **value-space** representation: parsing maps a lexical form into
//! the abstract value it denotes. It is deliberately NOT a term-identity key —
//! parsing discards the lexical form, so `"1"^^xsd:integer` and `"01"^^xsd:integer`
//! both become [`XsdValue::Integer`] with the exact value 1 even though
//! they are DISTINCT RDF terms (`sameTerm` is false). RDF term identity (`sameTerm`)
//! is the IR's `(lexical, datatype, language)` tuple, NOT this type. Consequently
//! `XsdValue` intentionally implements neither `PartialEq`/`Eq`/`Hash` (which would
//! falsely read as term identity) nor `PartialOrd`/`Ord` (value ordering is the
//! partial `value_cmp` free fn). It implements only `Clone`/`Debug`, so a consumer
//! can cache `HashMap<TermId, XsdValue>` keyed by the IR's `TermId`.

use purrdf_lex::diagnostic::{DiagnosticParameter, DiagnosticPresentation};

use crate::datatype::XsdDatatype;
use crate::exact;
use crate::temporal;

/// A parsed XSD value (value space). Variants are added per datatype family across
/// the foundation tasks; numeric first.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum XsdValue {
    /// `xsd:integer` and all derived integer datatypes, at any size. Small
    /// values stay inline in the exact integer representation.
    ///
    /// The `datatype` field carries the exact XSD derived type (e.g. `xsd:byte`,
    /// `xsd:unsignedLong`) so that `value_cmp` can distinguish types for cross-type
    /// equality while `value_cmp` still compares by value across integer subtypes
    /// (xsd:int 5 == xsd:long 5 per the SPARQL promotion rules).
    Integer {
        /// The exact integer value.
        value: exact::Integer,
        /// The exact XSD datatype (Integer, Long, Byte, UnsignedLong, etc.).
        datatype: XsdDatatype,
    },
    /// `xsd:decimal` at any coefficient magnitude and fractional scale.
    Decimal(exact::Decimal),
    /// `xsd:float` — IEEE single-precision.
    Float(f32),
    /// `xsd:double` — IEEE double-precision.
    Double(f64),
    /// `xsd:boolean`.
    Boolean(bool),
    /// `xsd:string` and its modeled derived types. Their values are character
    /// sequences in one shared space; the source RDF term retains its own datatype.
    String(String),
    /// `xsd:anyURI`, after fixed XML whitespace collapse. This primitive value
    /// space is disjoint from `xsd:string`, even for identical character sequences.
    AnyUri(String),
    /// `xsd:dateTime`.
    DateTime(temporal::DateTime),
    /// `xsd:date`.
    Date(temporal::Date),
    /// `xsd:time`.
    Time(temporal::Time),
    /// `xsd:duration` and its `dayTimeDuration`/`yearMonthDuration` subtypes.
    Duration(temporal::Duration),
    /// `xsd:gYear`, `xsd:gMonth`, `xsd:gDay`, `xsd:gYearMonth`, `xsd:gMonthDay`.
    Gregorian(temporal::Gregorian),
    /// `xsd:hexBinary` and `xsd:base64Binary` — a byte sequence.
    ///
    /// The `datatype` field distinguishes the two value spaces: even though the
    /// underlying representation is bytes in both cases, `hexBinary` and
    /// `base64Binary` are DIFFERENT value spaces and their values are INCOMPARABLE.
    Binary {
        /// The decoded byte sequence.
        bytes: Vec<u8>,
        /// Must be [`XsdDatatype::HexBinary`] or [`XsdDatatype::Base64Binary`].
        datatype: XsdDatatype,
    },
}

impl XsdValue {
    /// The XSD length-facet measure: Unicode scalar values for strings and
    /// already-collapsed anyURI values, octets for binary values. Other
    /// primitives have no length facet.
    #[must_use]
    pub fn facet_length(&self) -> Option<usize> {
        match self {
            Self::String(value) | Self::AnyUri(value) => Some(value.chars().count()),
            Self::Binary { bytes, .. } => Some(bytes.len()),
            _ => None,
        }
    }

    /// The XSD datatype this value belongs to.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use purrdf_xsd::{XsdDatatype, parse};
    ///
    /// // Derived integer values keep their exact datatype.
    /// let v = parse("5", XsdDatatype::Byte)?;
    /// assert_eq!(v.datatype(), XsdDatatype::Byte);
    /// # Ok::<(), purrdf_xsd::XsdError>(())
    /// ```
    #[must_use]
    pub fn datatype(&self) -> XsdDatatype {
        match self {
            Self::Integer { datatype, .. } => *datatype,
            Self::Decimal(_) => XsdDatatype::Decimal,
            Self::Float(_) => XsdDatatype::Float,
            Self::Double(_) => XsdDatatype::Double,
            Self::Boolean(_) => XsdDatatype::Boolean,
            Self::String(_) => XsdDatatype::String,
            Self::AnyUri(_) => XsdDatatype::AnyUri,
            Self::DateTime(_) => XsdDatatype::DateTime,
            Self::Date(_) => XsdDatatype::Date,
            Self::Time(_) => XsdDatatype::Time,
            Self::Duration(d) => d.datatype(),
            Self::Gregorian(g) => g.datatype(),
            Self::Binary { datatype, .. } => *datatype,
        }
    }

    /// Whether the value is in the SPARQL numeric tower (SPARQL 1.1 §17.1,
    /// "numeric"): an integer of any integer-family datatype, a decimal, a float
    /// or a double. Booleans, strings, temporal and binary values are not.
    #[must_use]
    pub const fn is_numeric(&self) -> bool {
        matches!(
            self,
            Self::Integer { .. } | Self::Decimal(_) | Self::Float(_) | Self::Double(_)
        )
    }

    /// Whether the value is on the exact branch of the numeric tower: an integer
    /// of any integer-family datatype or a decimal, of any size.
    #[must_use]
    pub const fn is_exact_numeric(&self) -> bool {
        matches!(self, Self::Integer { .. } | Self::Decimal(_))
    }

    /// The exact integer value of `datatype`.
    #[must_use]
    pub const fn from_exact_integer(value: exact::Integer, datatype: XsdDatatype) -> Self {
        Self::Integer { value, datatype }
    }

    /// The exact decimal value.
    #[must_use]
    pub const fn from_exact_decimal(value: exact::Decimal) -> Self {
        Self::Decimal(value)
    }

    /// The integer value when it fits in machine words.
    #[must_use]
    pub const fn as_i128(&self) -> Option<i128> {
        match self {
            Self::Integer { value, .. } => value.as_i128(),
            _ => None,
        }
    }

    /// The exact integer an integer-family value holds, of any size; `None` for
    /// every other variant.
    #[must_use]
    pub fn to_exact_integer(&self) -> Option<exact::Integer> {
        match self {
            Self::Integer { value, .. } => Some(value.clone()),
            _ => None,
        }
    }

    /// The exact decimal value an integer-family or decimal value holds, of any
    /// size; `None` for every other variant (a float or double converts only
    /// explicitly, through [`exact::Decimal::from_f64`]).
    #[must_use]
    pub fn to_exact_decimal(&self) -> Option<exact::Decimal> {
        match self {
            Self::Integer { value, .. } => Some(exact::Decimal::from_integer(value.clone())),
            Self::Decimal(decimal) => Some(decimal.clone()),
            _ => None,
        }
    }

    /// Checked heap retained by this value, read without decimal rendering.
    #[must_use]
    pub fn owned_heap_bytes(&self) -> Option<usize> {
        match self {
            Self::Integer { value, .. } => usize::try_from(value.heap_bytes()).ok(),
            Self::Decimal(value) => usize::try_from(value.heap_bytes()).ok(),
            Self::String(text) | Self::AnyUri(text) => Some(text.capacity()),
            Self::Binary { bytes, .. } => Some(bytes.capacity()),
            Self::DateTime(value) => usize::try_from(value.owned_heap_bytes()).ok(),
            Self::Time(value) => usize::try_from(value.owned_heap_bytes()).ok(),
            Self::Duration(value) => usize::try_from(value.owned_heap_bytes()).ok(),
            Self::Float(_)
            | Self::Double(_)
            | Self::Boolean(_)
            | Self::Date(_)
            | Self::Gregorian(_) => Some(0),
        }
    }

    /// The canonical lexical form of this value (XSD canonical mapping).
    ///
    /// # Examples
    ///
    /// ```rust
    /// use purrdf_xsd::{XsdDatatype, parse};
    ///
    /// assert_eq!(parse("+007", XsdDatatype::Integer)?.canonical_lexical(), "7");
    /// assert_eq!(parse("1", XsdDatatype::Boolean)?.canonical_lexical(), "true");
    /// # Ok::<(), purrdf_xsd::XsdError>(())
    /// ```
    #[must_use]
    pub fn canonical_lexical(&self) -> String {
        match self {
            Self::Integer { value, .. } => value.canonical_lexical(),
            Self::Decimal(d) => d.canonical_lexical(),
            Self::Float(f) => crate::numeric::canonical_float(*f),
            Self::Double(d) => crate::numeric::canonical_double(*d),
            Self::Boolean(b) => if *b { "true" } else { "false" }.to_string(),
            Self::String(s) | Self::AnyUri(s) => s.clone(),
            Self::DateTime(v) => v.canonical_lexical(),
            Self::Date(v) => v.canonical_lexical(),
            Self::Time(v) => v.canonical_lexical(),
            Self::Duration(v) => v.canonical_lexical(),
            Self::Gregorian(v) => v.canonical_lexical(),
            Self::Binary { bytes, datatype } => {
                // Only two binary datatypes exist; the constructor in `parse` guarantees
                // the variant carries HexBinary or Base64Binary. Use a total two-arm form.
                if *datatype == XsdDatatype::Base64Binary {
                    crate::binary::canonical_base64(bytes)
                } else {
                    crate::binary::canonical_hex(bytes)
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
/// Borrowed canonical nonnumeric text. DateTime/time and numeric exact text
/// use separately admitted prepared groups in governed callers; duration
/// rendering still needs a prepared native arithmetic path for wide seconds.
pub struct CanonicalNonNumeric<'a> {
    value: &'a XsdValue,
}

/// Select the native nonnumeric formatter while keeping the caller's value owner.
/// # Returns
/// None for a numeric family, whose rendering has native group scratch.
#[must_use]
pub fn canonical_non_numeric(value: &XsdValue) -> Option<CanonicalNonNumeric<'_>> {
    (!value.is_numeric()).then_some(CanonicalNonNumeric { value })
}

impl core::fmt::Display for CanonicalNonNumeric<'_> {
    fn fmt(&self, output: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self.value {
            XsdValue::Boolean(value) => output.write_str(if *value { "true" } else { "false" }),
            XsdValue::String(value) | XsdValue::AnyUri(value) => output.write_str(value),
            XsdValue::DateTime(value) => core::fmt::Display::fmt(value, output),
            XsdValue::Date(value) => core::fmt::Display::fmt(value, output),
            XsdValue::Time(value) => core::fmt::Display::fmt(value, output),
            XsdValue::Duration(value) => core::fmt::Display::fmt(value, output),
            XsdValue::Gregorian(value) => core::fmt::Display::fmt(value, output),
            XsdValue::Binary { bytes, datatype } if *datatype == XsdDatatype::Base64Binary => {
                core::fmt::Display::fmt(&crate::binary::Base64(bytes), output)
            }
            XsdValue::Binary { bytes, .. } => {
                core::fmt::Display::fmt(&purrdf_hash::hex::Upper(bytes), output)
            }
            _ => unreachable!("numeric families do not construct this view"),
        }
    }
}

/// Parse a lexical form into the XSD value space for a known [`XsdDatatype`].
///
/// Hard-fails on malformed input. This is the interning entry point: a consumer
/// parses once and caches the result keyed by the IR's `TermId` (the cache lives in
/// the consumer; this crate stays decoupled from `purrdf-core`).
///
/// # Examples
///
/// ```rust
/// use purrdf_xsd::{XsdDatatype, XsdValue, parse};
///
/// // Distinct lexical forms may denote ONE value (term identity is the IR's job).
/// let v = parse("042", XsdDatatype::Integer)?;
/// assert_eq!(v.as_i128(), Some(42));
///
/// let b = parse("1", XsdDatatype::Boolean)?;
/// assert!(matches!(b, XsdValue::Boolean(true)));
///
/// // Malformed lexicals hard-fail; derived integers are range-checked.
/// assert!(parse("4.2", XsdDatatype::Integer).is_err());
/// assert!(parse("300", XsdDatatype::Byte).is_err());
/// # Ok::<(), purrdf_xsd::XsdError>(())
/// ```
pub fn parse(lexical: &str, datatype: XsdDatatype) -> Result<XsdValue, XsdError> {
    use XsdDatatype as D;
    match datatype {
        // All integer-family datatypes share one parse path with range checking.
        D::Integer
        | D::Long
        | D::Int
        | D::Short
        | D::Byte
        | D::UnsignedLong
        | D::UnsignedInt
        | D::UnsignedShort
        | D::UnsignedByte
        | D::NonNegativeInteger
        | D::PositiveInteger
        | D::NonPositiveInteger
        | D::NegativeInteger => crate::numeric::parse_integer_typed(lexical, datatype)
            .map(|value| XsdValue::from_exact_integer(value, datatype)),
        D::Decimal => crate::numeric::parse_decimal(lexical).map(XsdValue::Decimal),
        D::Float => crate::numeric::parse_float(lexical).map(XsdValue::Float),
        D::Double => crate::numeric::parse_double(lexical).map(XsdValue::Double),
        D::Boolean => crate::simple::parse_boolean(lexical).map(XsdValue::Boolean),
        D::String | D::NormalizedString | D::Token => crate::simple::read_string(lexical, datatype)
            .map(|value| XsdValue::String(value.to_owned()))
            .map_err(|reason| XsdError::invalid(datatype, lexical, reason)),
        D::AnyUri => crate::simple::read_any_uri(lexical)
            .map(|value| XsdValue::AnyUri(value.to_string()))
            .map_err(|reason| XsdError::invalid(datatype, lexical, reason)),
        D::DateTime => temporal::parse_datetime(lexical).map(XsdValue::DateTime),
        D::DateTimeStamp => temporal::parse_datetime_stamp(lexical).map(XsdValue::DateTime),
        D::Date => temporal::parse_date(lexical).map(XsdValue::Date),
        D::Time => temporal::parse_time(lexical).map(XsdValue::Time),
        D::Duration | D::DayTimeDuration | D::YearMonthDuration => {
            temporal::parse_duration(datatype, lexical).map(XsdValue::Duration)
        }
        D::GYear | D::GMonth | D::GDay | D::GYearMonth | D::GMonthDay => {
            temporal::parse_gregorian(datatype, lexical).map(XsdValue::Gregorian)
        }
        D::HexBinary => {
            crate::binary::parse_hex(lexical).map(|bytes| XsdValue::Binary { bytes, datatype })
        }
        D::Base64Binary => {
            crate::binary::parse_base64(lexical).map(|bytes| XsdValue::Binary { bytes, datatype })
        }
    }
}

/// As [`parse`], but applies the XSD-1.0 lexical restriction for `Float`/`Double`
/// (rejects `+INF`). All other datatypes behave exactly as [`parse`].
///
/// # Examples
///
/// ```rust
/// use purrdf_xsd::{XsdDatatype, parse, parse_xsd10};
///
/// // XSD 1.1 (the default) accepts the `+INF` spelling; XSD 1.0 rejects it.
/// assert!(parse("+INF", XsdDatatype::Double).is_ok());
/// assert!(parse_xsd10("+INF", XsdDatatype::Double).is_err());
///
/// // The unsigned spelling is valid in both versions.
/// assert!(parse_xsd10("INF", XsdDatatype::Double).is_ok());
/// ```
pub fn parse_xsd10(s: &str, dt: XsdDatatype) -> Result<XsdValue, XsdError> {
    match dt {
        XsdDatatype::Float => crate::numeric::parse_float_xsd10(s).map(XsdValue::Float),
        XsdDatatype::Double => crate::numeric::parse_double_xsd10(s).map(XsdValue::Double),
        _ => parse(s, dt),
    }
}

/// Parse a lexical form by datatype IRI.
///
/// Returns `Ok(None)` when `datatype_iri` is **not** an XSD value-space datatype —
/// the caller then treats the literal as a plain (opaque) term. `Err` means the IRI
/// *is* an XSD value-space datatype but the lexical form is invalid. This cleanly
/// separates "unknown datatype" from "malformed lexical".
///
/// # Examples
///
/// ```rust
/// use purrdf_xsd::{XsdValue, parse_by_iri};
///
/// // A known XSD datatype IRI parses into the value space.
/// let v = parse_by_iri("true", "http://www.w3.org/2001/XMLSchema#boolean")?;
/// assert!(matches!(v, Some(XsdValue::Boolean(true))));
///
/// // An unknown datatype IRI is `Ok(None)` — an opaque literal, not an error.
/// let opaque = parse_by_iri("anything", "http://example.org/customType")?;
/// assert!(opaque.is_none());
///
/// // A known datatype with a malformed lexical IS an error.
/// assert!(parse_by_iri("maybe", "http://www.w3.org/2001/XMLSchema#boolean").is_err());
/// # Ok::<(), purrdf_xsd::XsdError>(())
/// ```
pub fn parse_by_iri(lexical: &str, datatype_iri: &str) -> Result<Option<XsdValue>, XsdError> {
    match XsdDatatype::from_iri(datatype_iri) {
        Some(dt) => parse(lexical, dt).map(Some),
        None => Ok(None),
    }
}

/// A native numeric lexical/value-space result that owns no error lexical.
#[derive(Debug)]
pub enum ParsedNumeric {
    /// The numeric value was read successfully.
    Value(XsdValue),
    /// Ordinary F&O lexical/value-space refusal, separately from storage.
    Invalid(Option<ErrorCode>),
    /// Dispatch belongs to another native datatype, never an unsupported refusal.
    OtherDatatype,
}

/// The existing numeric reader over fallible exact destinations. A caller
/// admits the checked native NumericParseLayout before invoking this entry.
///
/// # Errors
/// Physical allocation/layout refusal is returned independently of lexical
/// classification and cannot be silently converted into an unbound answer.
pub fn try_parse_numeric(
    lexical: &str,
    datatype: XsdDatatype,
    xsd10: bool,
) -> Result<ParsedNumeric, crate::bigint::LimbScratchError> {
    use crate::numeric::NumericReadError;
    let Some(layout) = exact::cost::numeric_parse_layout(lexical, datatype, xsd10)? else {
        return Ok(ParsedNumeric::OtherDatatype);
    };
    if layout.is_invalid() {
        return Ok(ParsedNumeric::Invalid(layout.error_code()));
    }
    let exact_result = |error: exact::ExactParseError| match error {
        exact::ExactParseError::Storage(error) => Err(error),
        other => Ok(ParsedNumeric::Invalid(other.code())),
    };
    if datatype.is_integer_family() {
        return match crate::numeric::read_integer_typed(lexical, datatype) {
            Ok(value) => Ok(ParsedNumeric::Value(XsdValue::from_exact_integer(
                exact::Integer::from_i128(value),
                datatype,
            ))),
            Err(NumericReadError::Invalid) => Ok(ParsedNumeric::Invalid(Some(ErrorCode::Forg0001))),
            Err(NumericReadError::OutOfRange(reason)) => {
                match exact::Integer::try_from_lexical(lexical) {
                    Ok(value) if value.as_i128().is_some() => {
                        Ok(ParsedNumeric::Invalid(reason::classify(datatype, reason)))
                    }
                    Ok(value) if datatype.admits_integer(&value) => Ok(ParsedNumeric::Value(
                        XsdValue::from_exact_integer(value, datatype),
                    )),
                    Ok(_) => Ok(ParsedNumeric::Invalid(reason::classify(
                        datatype,
                        reason::OUTSIDE_DATATYPE,
                    ))),
                    Err(error) => exact_result(error),
                }
            }
        };
    }
    match datatype {
        XsdDatatype::Decimal => match crate::numeric::read_decimal(lexical) {
            Ok(value) => Ok(ParsedNumeric::Value(XsdValue::Decimal(
                exact::Decimal::from_bounded(&value),
            ))),
            Err(NumericReadError::Invalid) => Ok(ParsedNumeric::Invalid(Some(ErrorCode::Forg0001))),
            Err(NumericReadError::OutOfRange(_)) => match exact::Decimal::try_from_lexical(lexical)
            {
                Ok(value) => Ok(ParsedNumeric::Value(XsdValue::from_exact_decimal(value))),
                Err(error) => exact_result(error),
            },
        },
        XsdDatatype::Float | XsdDatatype::Double => {
            // The allocation-free native layout has already classified this
            // primitive branch as valid; no owned refusal is constructed.
            let value = if xsd10 {
                parse_xsd10(lexical, datatype)
            } else {
                parse(lexical, datatype)
            };
            Ok(match value {
                Ok(value) => ParsedNumeric::Value(value),
                Err(error) => ParsedNumeric::Invalid(error.code()),
            })
        }
        _ => Ok(ParsedNumeric::OtherDatatype),
    }
}

/// A native parse answer whose lexical refusal requires no owned diagnostic text.
#[derive(Debug)]
pub enum ParsedValue {
    /// The value's buffers remain covered by the caller's original Memory owner.
    Value(XsdValue),
    /// Malformed or out-of-range input, with the original F&O classification.
    Invalid(Option<ErrorCode>),
}

/// Parse every modeled XSD value through its native reader and original memory account.
/// The caller must retain that account with the returned owned value; scratch is
/// destroyed and released before this method returns.
///
/// # Errors
/// Returns layout, admission or allocator refusal separately from lexical invalidity.
pub fn try_parse_with_memory<S: purrdf_lex::allocation::Admission + ?Sized>(
    lexical: &str,
    datatype: XsdDatatype,
    xsd10: bool,
    memory: &mut purrdf_lex::allocation::Memory<'_, S>,
) -> Result<ParsedValue, purrdf_lex::allocation::StorageError> {
    use XsdDatatype as D;
    use purrdf_lex::allocation::StorageError;
    let storage_error = |error| match error {
        crate::bigint::LimbScratchError::SizeOverflow => StorageError::SizeOverflow,
        crate::bigint::LimbScratchError::AllocationFailed => StorageError::AllocationFailed,
        crate::bigint::LimbScratchError::Storage(error) => error,
        crate::bigint::LimbScratchError::Destinations { .. }
        | crate::bigint::LimbScratchError::Capacity { .. }
        | crate::bigint::LimbScratchError::Exhausted { .. }
        | crate::bigint::LimbScratchError::Retained { .. } => StorageError::AdmissionFailed,
    };
    if let Some(layout) =
        exact::cost::numeric_parse_layout(lexical, datatype, xsd10).map_err(storage_error)?
    {
        if layout.is_invalid() {
            return Ok(ParsedValue::Invalid(layout.error_code()));
        }
        let peak = layout.required_bytes();
        memory.add_bytes(peak)?;
        let parsed = try_parse_numeric(lexical, datatype, xsd10).map_err(storage_error);
        let answer = match parsed {
            Ok(ParsedNumeric::Value(value)) => {
                let Some(retained) = value.owned_heap_bytes() else {
                    drop(value);
                    memory.release_bytes(peak)?;
                    return Err(StorageError::SizeOverflow);
                };
                let Some(scratch) = peak.checked_sub(retained) else {
                    drop(value);
                    memory.release_bytes(peak)?;
                    return Err(StorageError::SizeOverflow);
                };
                memory.release_bytes(scratch)?;
                return Ok(ParsedValue::Value(value));
            }
            Ok(ParsedNumeric::Invalid(code)) => Ok(ParsedValue::Invalid(code)),
            Ok(ParsedNumeric::OtherDatatype) => Err(StorageError::SizeOverflow),
            Err(error) => Err(error),
        };
        memory.release_bytes(peak)?;
        return answer;
    }
    match datatype {
        D::Boolean => Ok(match crate::simple::read_boolean(lexical) {
            Ok(value) => ParsedValue::Value(XsdValue::Boolean(value)),
            Err(_) => ParsedValue::Invalid(Some(ErrorCode::Forg0001)),
        }),
        D::String | D::NormalizedString | D::Token => {
            match crate::simple::read_string(lexical, datatype) {
                Ok(value) => Ok(ParsedValue::Value(XsdValue::String(memory.string(value)?))),
                Err(_) => Ok(ParsedValue::Invalid(Some(ErrorCode::Forg0001))),
            }
        }
        D::AnyUri => match crate::simple::read_any_uri(lexical) {
            Ok(value) => Ok(ParsedValue::Value(XsdValue::AnyUri(memory.format(&value)?))),
            Err(_) => Ok(ParsedValue::Invalid(Some(ErrorCode::Forg0001))),
        },
        D::HexBinary | D::Base64Binary => {
            use crate::binary::{BinaryPlan, BinaryReadError};
            let plan = match BinaryPlan::new(datatype, lexical) {
                Ok(plan) => plan,
                Err(BinaryReadError::InvalidLexical { .. }) => {
                    return Ok(ParsedValue::Invalid(Some(ErrorCode::Forg0001)));
                }
                Err(_) => return Err(StorageError::SizeOverflow),
            };
            let mut bytes = Vec::new();
            memory.reserve(&mut bytes, plan.len())?;
            bytes.resize(plan.len(), 0);
            if let Err(error) = plan.decode_into(&mut bytes) {
                memory.release_vec(bytes)?;
                return match error {
                    BinaryReadError::InvalidLexical { .. } => {
                        Ok(ParsedValue::Invalid(Some(ErrorCode::Forg0001)))
                    }
                    _ => Err(StorageError::SizeOverflow),
                };
            }
            Ok(ParsedValue::Value(XsdValue::Binary { bytes, datatype }))
        }
        D::DateTime
        | D::DateTimeStamp
        | D::Date
        | D::Time
        | D::Duration
        | D::DayTimeDuration
        | D::YearMonthDuration
        | D::GYear
        | D::GMonth
        | D::GDay
        | D::GYearMonth
        | D::GMonthDay => {
            match temporal::preflight_temporal(lexical, datatype)
                .expect("the modeled temporal family has its native reader")
            {
                Ok(()) => {}
                Err(temporal::TemporalReadError::Storage(error)) => {
                    return Err(storage_error(error));
                }
                Err(error) => return Ok(ParsedValue::Invalid(error.code())),
            }
            memory.scope(|memory| {
                let peak =
                    temporal::temporal_parse_bytes(lexical, datatype).map_err(storage_error)?;
                memory.add_bytes(peak)?;
                match temporal::read_temporal(lexical, datatype)
                    .expect("the modeled temporal family has its native reader")
                {
                    Ok(value) => {
                        let scratch = value
                            .owned_heap_bytes()
                            .and_then(|retained| peak.checked_sub(retained))
                            .ok_or(StorageError::SizeOverflow)?;
                        memory.release_bytes(scratch)?;
                        Ok(ParsedValue::Value(value))
                    }
                    Err(temporal::TemporalReadError::Storage(error)) => Err(storage_error(error)),
                    Err(error) => {
                        memory.release_bytes(peak)?;
                        Ok(ParsedValue::Invalid(error.code()))
                    }
                }
            })
        }
        D::Integer
        | D::Long
        | D::Int
        | D::Short
        | D::Byte
        | D::UnsignedLong
        | D::UnsignedInt
        | D::UnsignedShort
        | D::UnsignedByte
        | D::NonNegativeInteger
        | D::PositiveInteger
        | D::NonPositiveInteger
        | D::NegativeInteger
        | D::Decimal
        | D::Float
        | D::Double => Err(StorageError::SizeOverflow),
    }
}

/// Native parser refusal accompanying an invalid XSD lexical form.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum LexicalCause {
    /// The standard floating-point parser rejected the digits.
    Float(std::num::ParseFloatError),
    /// The hexadecimal parser rejected the length or a digit.
    Hex(purrdf_hash::hex::HexError),
}

impl LexicalCause {
    fn native(&self) -> &(dyn thin_rust_error::NativeError + 'static) {
        match self {
            Self::Float(error) => error,
            Self::Hex(error) => error,
        }
    }
}

impl thin_rust_error::StructuredError for LexicalCause {
    fn visit<'e>(&'e self, visitor: &mut dyn thin_rust_error::ErrorVisitor<'e>) {
        self.native().visit(visitor);
    }
}

/// A failure to map a lexical form into the XSD value space. Malformed input is a
/// hard error (never a silent default), per the project's no-optionality rule.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum XsdError {
    /// The lexical form is not valid for the target datatype.
    InvalidLexical {
        /// The datatype the lexical was being parsed as.
        datatype: XsdDatatype,
        /// The offending lexical form.
        lexical: String,
        /// A short, stable explanation.
        reason: &'static str,
        /// The original parser refusal when the lexical check has one.
        cause: Option<LexicalCause>,
    },
    /// The lexical form is well-formed but exceeds a genuinely bounded target
    /// (for example, a derived integer subtype or a calendar year). Arbitrary
    /// `xsd:integer` and `xsd:decimal` values remain exact.
    OutOfRange {
        /// The datatype the lexical was being parsed as.
        datatype: XsdDatatype,
        /// The offending lexical form.
        lexical: String,
        /// A short, stable explanation of which bound was exceeded.
        reason: &'static str,
    },
    /// Division by zero for an exact numeric type (integer or decimal). Per
    /// SPARQL §17.4 / XPath `op:numeric-divide`, dividing an `xsd:integer` or
    /// `xsd:decimal` by zero is a hard type error. Float and double division by zero
    /// follows IEEE 754 (yields ±INF or NaN) and is NOT an error.
    DivisionByZero {
        /// The datatype of the dividend (the numerator operand).
        datatype: XsdDatatype,
    },
    /// An arithmetic or unary operation was applied to a non-numeric value (e.g.
    /// `numeric_unary_minus` on a boolean). SPARQL treats this as a type error.
    TypeMismatch {
        /// A short description of what was expected vs. what was received.
        reason: &'static str,
    },
    /// The result of an operation is genuinely **under-determined by the data** —
    /// distinct from [`Self::TypeMismatch`] (the operand *types* are fine; a
    /// static check cannot reject the expression) and from [`Self::OutOfRange`]
    /// (the value exists but this crate cannot represent it). Examples: instant
    /// subtraction where exactly one operand carries a timezone (XSD's partial
    /// order has no defined answer for the mix), or dividing two value-
    /// incommensurable `xsd:duration`s (a months-shaped dividend against a
    /// seconds-shaped divisor). The crate already treats indeterminacy as
    /// first-class elsewhere (`value_cmp`'s `None`, `range::TemporalBounds::Indeterminate`);
    /// this variant gives it the same status inside `Result`.
    Indeterminate {
        /// A short, stable explanation of what is indeterminate and why.
        reason: &'static str,
    },
    /// An operation of the exact tower refused, with the typed reason and its
    /// XPath F&O error code ([`exact::ExactError::code`]) — for example a
    /// quotient with no finite decimal expansion under
    /// [`exact::DivisionPolicy::Exact`].
    Exact(exact::ExactError),
    /// A native exact value destination refused independently of its lexical
    /// validity. This carries no XPath F&O value-space code.
    Storage(crate::bigint::LimbScratchError),
}

impl thin_rust_error::StructuredError for XsdError {
    thin_rust_error::error_visit! {
        InvalidLexical { datatype, lexical, reason, cause } => "xsd-invalid-lexical" {
            "datatype" => Identifier(datatype.iri()), "lexical" => Text(lexical), "reason" => Text(reason),
            "cause" => Value(cause.as_ref().map_or(thin_rust_error::ErrorValue::Absent, |cause| thin_rust_error::ErrorValue::Cause(cause))),
        },
        OutOfRange { datatype, lexical, reason } => "xsd-out-of-range" {
            "datatype" => Identifier(datatype.iri()), "lexical" => Text(lexical), "reason" => Text(reason),
        },
        DivisionByZero { datatype } => "xsd-division-by-zero" { "datatype" => Identifier(datatype.iri()) },
        TypeMismatch { reason } => "xsd-type-mismatch" { "reason" => Text(reason) },
        Indeterminate { reason } => "xsd-indeterminate" { "reason" => Text(reason) },
        Exact(error) => "xsd-exact" { "cause" => Cause(error) },
        Storage(error) => "xsd-storage" { "cause" => Cause(error) },
    }
}

impl XsdError {
    /// [`XsdError::InvalidLexical`] for `lexical` read as `datatype`: the one
    /// constructor every lexical-space check reports its refusal through.
    pub(crate) fn invalid(datatype: XsdDatatype, lexical: &str, reason: &'static str) -> Self {
        Self::InvalidLexical {
            datatype,
            lexical: lexical.to_owned(),
            reason,
            cause: None,
        }
    }
}

impl XsdError {
    /// The XPath and XQuery Functions and Operators 3.1 error this failure is, for the
    /// numeric operations and the lexical mappings; `None` for a failure F&O gives no
    /// numeric code (an indeterminate result, a temporal range).
    ///
    /// * [`ErrorCode::Forg0001`] — a malformed lexical form, or a derived-type value
    ///   outside its facets (`xsd:byte` of `300`);
    /// * [`ErrorCode::Foar0001`] — exact division by zero;
    /// * [`ErrorCode::Foar0002`] — an exact quotient the caller's
    ///   [`exact::DivisionPolicy`] cannot express (a non-terminating one under
    ///   [`exact::DivisionPolicy::Exact`]), or a decimal scale past `u32::MAX` digits;
    /// * [`ErrorCode::Foca0002`] — `NaN` or an infinity cast to `xsd:decimal` or an
    ///   integer type;
    /// * [`ErrorCode::Foca0003`] — explicit integer narrowing through
    ///   [`exact::Integer::to_i128`] cannot fit the requested machine word;
    ///   [`parse`] itself never raises it, since `xsd:integer` is unbounded;
    /// * [`ErrorCode::Xpty0004`] — an operand of the wrong type.
    ///
    /// ```rust
    /// use purrdf_xsd::exact::DivisionPolicy;
    /// use purrdf_xsd::numeric::numeric_div_with_policy;
    /// use purrdf_xsd::{ErrorCode, XsdDatatype, parse};
    ///
    /// assert_eq!(parse("300", XsdDatatype::Byte).unwrap_err().code(), Some(ErrorCode::Forg0001));
    /// let one = parse("1", XsdDatatype::Integer)?;
    /// let three = parse("3", XsdDatatype::Integer)?;
    /// let refused = numeric_div_with_policy(&one, &three, DivisionPolicy::Exact).unwrap_err();
    /// assert_eq!(refused.code(), Some(ErrorCode::Foar0002));
    /// # Ok::<(), purrdf_xsd::XsdError>(())
    /// ```
    #[must_use]
    pub fn code(&self) -> Option<ErrorCode> {
        match self {
            Self::InvalidLexical { .. } => Some(ErrorCode::Forg0001),
            Self::OutOfRange {
                datatype, reason, ..
            } => reason::classify(*datatype, reason),
            Self::DivisionByZero { .. } => Some(ErrorCode::Foar0001),
            Self::TypeMismatch { .. } => Some(ErrorCode::Xpty0004),
            Self::Indeterminate { .. } => None,
            Self::Exact(error) => Some(error.code()),
            Self::Storage(_) => None,
        }
    }
}

/// An error code of XPath and XQuery Functions and Operators 3.1 (Appendix C), as
/// [`XsdError::code`] and [`exact::ExactError::code`] report it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum ErrorCode {
    /// `err:FOAR0001`: division by zero.
    Foar0001,
    /// `err:FOAR0002`: numeric operation overflow/underflow — here, a result the
    /// caller's configuration cannot express.
    Foar0002,
    /// `err:FOCA0001`: input value too large for decimal.
    Foca0001,
    /// `err:FOCA0002`: invalid lexical value (here: `NaN` or an infinity cast to an
    /// exact type).
    Foca0002,
    /// `err:FOCA0003`: input value too large for integer.
    Foca0003,
    /// `err:FOCA0006`: string to be cast to decimal has too many digits of precision.
    Foca0006,
    /// `err:FORG0001`: invalid value for cast/constructor.
    Forg0001,
    /// `err:XPTY0004`: type error — an operand of the wrong type.
    Xpty0004,
}

impl ErrorCode {
    /// The code as F&O writes it, `err:` prefix included (`"err:FOAR0002"`).
    #[must_use]
    pub const fn qname(self) -> &'static str {
        match self {
            Self::Foar0001 => "err:FOAR0001",
            Self::Foar0002 => "err:FOAR0002",
            Self::Foca0001 => "err:FOCA0001",
            Self::Foca0002 => "err:FOCA0002",
            Self::Foca0003 => "err:FOCA0003",
            Self::Foca0006 => "err:FOCA0006",
            Self::Forg0001 => "err:FORG0001",
            Self::Xpty0004 => "err:XPTY0004",
        }
    }

    /// The code's local name, without the `err:` prefix (`"FOAR0002"`).
    #[must_use]
    pub const fn local_name(self) -> &'static str {
        self.qname().split_at("err:".len()).1
    }

    /// Every code, in declaration order.
    pub const ALL: [Self; 8] = [
        Self::Foar0001,
        Self::Foar0002,
        Self::Foca0001,
        Self::Foca0002,
        Self::Foca0003,
        Self::Foca0006,
        Self::Forg0001,
        Self::Xpty0004,
    ];
}

impl std::fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.qname())
    }
}

/// The stable `reason` of every [`XsdError::OutOfRange`] a numeric limit produces —
/// one string per F&O error it classifies as ([`classify`]), so the code is a pure
/// function of the error and never of where it was raised.
pub(crate) mod reason {
    use super::ErrorCode;
    use crate::datatype::XsdDatatype;

    /// An integer lexical form past `i128`, read by the bounded integer parser
    /// (`err:FOCA0003`, or `err:FOCA0001` read as a decimal).
    pub(crate) const INTEGER_TOO_LARGE: &str = "integer magnitude exceeds i128";
    /// A decimal lexical form with more than 18 fractional digits, read by the
    /// bounded decimal parser (`err:FOCA0006`).
    pub(crate) const DECIMAL_TOO_PRECISE: &str = "decimal scale exceeds 18";
    /// A derived-type value outside its facets (`err:FORG0001`).
    pub(crate) const OUTSIDE_DATATYPE: &str = "value outside datatype range";

    /// Whether `datatype` is an integer type with both a lower and an upper facet
    /// bound (`xsd:long`, `xsd:unsignedByte`, …), as opposed to `xsd:integer` and the
    /// four sign-restricted types, which are unbounded on one side at least.
    const fn has_finite_range(datatype: XsdDatatype) -> bool {
        use XsdDatatype as D;
        matches!(
            datatype,
            D::Long
                | D::Int
                | D::Short
                | D::Byte
                | D::UnsignedLong
                | D::UnsignedInt
                | D::UnsignedShort
                | D::UnsignedByte
        )
    }

    /// The F&O code of an [`super::XsdError::OutOfRange`] with this `reason`: the
    /// three lexical limits above, and every arithmetic overflow of the bounded
    /// machine-word operators (`err:FOAR0002`).
    pub(crate) fn classify(datatype: XsdDatatype, reason: &str) -> Option<ErrorCode> {
        Some(match reason {
            INTEGER_TOO_LARGE if datatype == XsdDatatype::Decimal => ErrorCode::Foca0001,
            // A bounded derived type (`xsd:long` …) refuses past its own facets.
            INTEGER_TOO_LARGE if has_finite_range(datatype) => ErrorCode::Forg0001,
            INTEGER_TOO_LARGE => ErrorCode::Foca0003,
            DECIMAL_TOO_PRECISE => ErrorCode::Foca0006,
            OUTSIDE_DATATYPE => ErrorCode::Forg0001,
            _ if datatype.is_numeric() => ErrorCode::Foar0002,
            _ => return None,
        })
    }
}

impl XsdError {
    /// The failure as a typed [`DiagnosticPresentation`]: a stable message identity per
    /// condition (`xsd-invalid-lexical`, `xsd-out-of-range`, `xsd-division-by-zero`,
    /// `xsd-type-mismatch`, `xsd-indeterminate`, `xsd-exact`), the error's fields as
    /// typed text arguments, the XPath F&O code ([`Self::code`]) as the `code` argument
    /// when it has one, and English identical to this error's
    /// [`Display`](std::fmt::Display) rendering. A host reads the condition and its F&O
    /// code without parsing English.
    ///
    /// ```rust
    /// use purrdf_xsd::{XsdDatatype, parse};
    ///
    /// let error = parse("300", XsdDatatype::Byte).unwrap_err();
    /// let presentation = error.presentation();
    /// assert_eq!(presentation.message_id(), "xsd-out-of-range");
    /// assert!(presentation.english().ends_with("(err:FORG0001)"));
    /// assert_eq!(presentation.english(), error.to_string());
    /// ```
    #[must_use]
    #[expect(
        clippy::literal_string_with_formatting_args,
        reason = "these templates are interpreted and contract-checked by DiagnosticPresentation"
    )]
    pub fn presentation(&self) -> DiagnosticPresentation {
        use purrdf_lex::diagnostic::DiagnosticValue::Text;
        let parameter =
            |name: &str, value: &str| DiagnosticParameter::new(name, Text(value.to_owned()));
        let (identity, template, mut parameters) = match self {
            Self::InvalidLexical {
                datatype,
                lexical,
                reason,
                ..
            } => (
                "xsd-invalid-lexical",
                "invalid lexical form {lexical:?} for <{datatype}>: {reason}",
                vec![
                    parameter("lexical", lexical),
                    parameter("datatype", datatype.iri()),
                    parameter("reason", reason),
                ],
            ),
            Self::OutOfRange {
                datatype,
                lexical,
                reason,
            } => (
                "xsd-out-of-range",
                "lexical form {lexical:?} is out of representable range for <{datatype}>: {reason}",
                vec![
                    parameter("lexical", lexical),
                    parameter("datatype", datatype.iri()),
                    parameter("reason", reason),
                ],
            ),
            Self::DivisionByZero { datatype } => (
                "xsd-division-by-zero",
                "division by zero for <{datatype}>",
                vec![parameter("datatype", datatype.iri())],
            ),
            Self::TypeMismatch { reason } => (
                "xsd-type-mismatch",
                "type mismatch: {reason}",
                vec![parameter("reason", reason)],
            ),
            Self::Indeterminate { reason } => (
                "xsd-indeterminate",
                "indeterminate: {reason}",
                vec![parameter("reason", reason)],
            ),
            Self::Exact(error) => (
                "xsd-exact",
                "{reason}",
                vec![parameter("reason", &error.to_string())],
            ),
            Self::Storage(error) => (
                "xsd-storage",
                "native numeric storage refused: {reason}",
                vec![parameter("reason", &error.to_string())],
            ),
        };
        let template = match self.code() {
            Some(code) => {
                parameters.push(parameter("code", code.qname()));
                format!("{template} ({{code}})")
            }
            None => template.to_owned(),
        };
        // Validation judges only the identity, the template and the parameter names,
        // which are literals fixed per arm; field values are spliced in and never re-read
        // as template text. `every_error_presents_its_code` constructs every arm.
        DiagnosticPresentation::new(identity, &template, parameters)
            .expect("XSD templates and typed argument sets agree")
    }
}

impl std::fmt::Display for XsdError {
    /// The condition, then its XPath F&O code in parentheses when it has one —
    /// For example, an out-of-range byte lexical carries `err:FORG0001`,
    /// so every surface that reports the error names
    /// the code; [`Self::presentation`] gives the same text typed.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.presentation().english())
    }
}

thin_rust_error::error_sources!(XsdError, patterns
    Self::InvalidLexical { cause: Some(cause), .. } => cause.native(),
    Self::Exact(cause) => cause,
    Self::Storage(cause) => cause,
);
