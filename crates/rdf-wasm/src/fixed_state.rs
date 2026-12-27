// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Fixed state images for JavaScript.
//!
//! `new FixedState(declaration)` compiles a JSON layout declaration and
//! allocates a canonical image. Integer fields are read and written as exact
//! `BigInt` values: a JavaScript `number` holds 53 bits, so the 64-bit
//! domain crosses the boundary only as a `BigInt`. Field identifiers and
//! element indexes are a `BigInt` or a safe nonnegative integral `number`.
//! Every lossy or out-of-domain host value is refused before the image
//! changes, with the native refusal's code.
//!
//! The declaration is one JSON object:
//!
//! ```json
//! {"size": 132,
//!  "fields": [{"id": 1, "name": "temperature", "type": "signed", "bits": 16,
//!              "count": 32, "bit_offset": 0, "stride_bits": 32}],
//!  "dictionaries": [], "tables": [], "records": [], "reserved": []}
//! ```
//!
//! A field's `type` is `unsigned`, `signed`, `scaled`, `boolean`, `enum`,
//! `bytes`, `reference` or `presence`, with the parameters of that kind:
//! `bits`, `signed`, `exponent`, `unit`, `dictionary`, `length`, `table` or
//! `of`. Table values are UTF-8 text.

use purrdf_layout::{
    AccessError, DictionarySpec, FieldRef, FieldSpec, InstanceId, Kind, KindSpec, Layout,
    LayoutSpec, PhysicalSpec, PlacementSpec, RecordSpec, RegionSpec, SchemaSpec, StateImage,
    TableSpec, Value,
};
use purrdf_lex::allocation::{Admission, Memory, Resident, StorageError};
use purrdf_lex::json;
use thin_rust_error::{ErrorValue, ErrorVisitor, StructuredError};
use wasm_bindgen::prelude::*;

/// The largest declaration text accepted, in bytes.
const DECLARATION_LIMIT: usize = 1 << 20;

const SPEC_CODE: &str = "purrdf-wasm-fixed-state-declaration";
const HOST_CODE: &str = "purrdf-wasm-fixed-state-host-value";
const NATIVE_CAUSE_CODE: &str = "purrdf-wasm-fixed-state-native-cause";

struct WireLayout {
    size: u64,
    fields: Vec<WireField>,
    dictionaries: Vec<DictionarySpec>,
    tables: Vec<WireTable>,
    records: Vec<RecordSpec>,
    reserved: Vec<RegionSpec>,
}

purrdf_lex::json_record!(impl FromJson for WireLayout as "struct WireLayout" {
    "size" => size: required,
    "fields" => fields: required,
    "dictionaries" => dictionaries: defaulted,
    "tables" => tables: defaulted,
    "records" => records: defaulted,
    "reserved" => reserved: defaulted,
});

struct WireField {
    id: u32,
    name: String,
    kind: String,
    bits: Option<u8>,
    signed: Option<bool>,
    exponent: Option<i8>,
    unit: Option<String>,
    dictionary: Option<u32>,
    table: Option<u32>,
    length: Option<u32>,
    of: Option<u32>,
    count: Option<u64>,
    bit_offset: u64,
    stride_bits: u64,
    big_endian: bool,
}

purrdf_lex::json_record!(impl FromJson for WireField as "struct WireField" {
    "id" => id: required,
    "name" => name: required,
    "type" => kind: required,
    "bits" => bits: optional,
    "signed" => signed: optional,
    "exponent" => exponent: optional,
    "unit" => unit: optional,
    "dictionary" => dictionary: optional,
    "table" => table: optional,
    "length" => length: optional,
    "of" => of: optional,
    "count" => count: optional,
    "bit_offset" => bit_offset: required,
    "stride_bits" => stride_bits: defaulted,
    "big_endian" => big_endian: defaulted,
});

struct WireTable {
    id: u32,
    name: String,
    values: Vec<String>,
}

purrdf_lex::json_record!(impl FromJson for WireTable as "struct WireTable" {
    "id" => id: required,
    "name" => name: required,
    "values" => values: required,
});

/// A refused declaration or host value, with its stable code. A refusal
/// raised by the native engine also carries that error's structured fields as
/// JSON, so a host reads them without parsing the message.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Refusal {
    pub(crate) message: String,
    pub(crate) code: &'static str,
    pub(crate) native_cause_json: Option<String>,
}

enum Boundary<'a> {
    DeclarationSize(usize),
    Declaration {
        field: &'a WireField,
        missing: Option<&'static str>,
    },
    Integer {
        name: &'a str,
        signed: bool,
        value: HostValue,
    },
    Identifier(u64),
    Kind {
        expected: &'a str,
        actual: AccessError,
    },
}

enum HostValue {
    Number(u64),
    BigInt(String),
    Other(String),
}

impl HostValue {
    fn capture(value: &JsValue) -> Self {
        if value.is_bigint() {
            Self::BigInt(bigint_digits(value))
        } else if let Some(number) = value.as_f64() {
            Self::Number(number.to_bits())
        } else {
            Self::Other(
                value
                    .js_typeof()
                    .as_string()
                    .expect("typeof returns a string"),
            )
        }
    }
}

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_name = String)]
    fn bigint_digits(value: &JsValue) -> String;
}

impl std::fmt::Display for Boundary<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DeclarationSize(bytes) => write!(
                f,
                "the declaration is {bytes} bytes, above the {DECLARATION_LIMIT}-byte limit"
            ),
            Self::Declaration {
                field,
                missing: Some(parameter),
            } => write!(
                f,
                "field {} of type {} needs {parameter}",
                field.id, field.kind
            ),
            Self::Declaration {
                field,
                missing: None,
            } => write!(f, "unknown field type {:?}", field.kind),
            Self::Integer {
                name, signed: true, ..
            } => write!(
                f,
                "{name} must be an integer within signed 64 bits (bigint or safe number)"
            ),
            Self::Integer {
                name,
                signed: false,
                ..
            } => write!(
                f,
                "{name} must be a nonnegative integer within 64 bits (bigint or safe number)"
            ),
            Self::Identifier(_) => f.write_str("field must be an identifier within 32 bits"),
            Self::Kind { expected, .. } => write!(f, "the field is not {expected}"),
        }
    }
}

impl StructuredError for Boundary<'_> {
    fn visit<'a>(&'a self, visitor: &mut dyn ErrorVisitor<'a>) {
        match self {
            Self::DeclarationSize(bytes) => {
                visitor.variant(SPEC_CODE);
                visitor.value(Some("reason"), ErrorValue::Code("input-limit"));
                visitor.value(Some("bytes"), ErrorValue::Unsigned(*bytes as u128));
                visitor.value(
                    Some("limit"),
                    ErrorValue::Unsigned(DECLARATION_LIMIT as u128),
                );
            }
            Self::Declaration { field, missing } => {
                visitor.variant(SPEC_CODE);
                visitor.value(Some("field"), ErrorValue::Unsigned(field.id.into()));
                visitor.value(Some("type"), ErrorValue::Text(&field.kind));
                visitor.value(
                    Some("reason"),
                    ErrorValue::Code(if missing.is_some() {
                        "missing-parameter"
                    } else {
                        "unknown-type"
                    }),
                );
                visitor.value(
                    Some("parameter"),
                    missing.map_or(ErrorValue::Absent, ErrorValue::Code),
                );
            }
            Self::Integer {
                name,
                signed,
                value,
            } => {
                visitor.variant(HOST_CODE);
                visitor.value(Some("argument"), ErrorValue::Code(name));
                visitor.value(Some("signed"), ErrorValue::Boolean(*signed));
                visitor.value(Some("bits"), ErrorValue::Unsigned(64));
                let (kind, operand) = match value {
                    HostValue::Number(bits) => ("number", ErrorValue::Float64Bits(*bits)),
                    HostValue::BigInt(digits) => ("bigint", ErrorValue::Text(digits)),
                    HostValue::Other(kind) => (kind.as_str(), ErrorValue::Absent),
                };
                visitor.value(Some("type"), ErrorValue::Code(kind));
                visitor.value(Some("value"), operand);
            }
            Self::Identifier(id) => {
                visitor.variant(HOST_CODE);
                visitor.value(Some("argument"), ErrorValue::Code("field"));
                visitor.value(Some("bits"), ErrorValue::Unsigned(32));
                visitor.value(Some("value"), ErrorValue::Unsigned((*id).into()));
            }
            Self::Kind { expected, actual } => {
                actual.visit(visitor);
                visitor.value(Some("expected"), ErrorValue::Code(expected));
            }
        }
    }
}

impl Refusal {
    fn host(message: impl Into<String>, code: &'static str) -> Self {
        Self {
            message: message.into(),
            code,
            native_cause_json: None,
        }
    }

    /// The native error's message, variant code and structured fields. An
    /// error whose fields cannot be rendered is refused under its own code
    /// and says why, rather than losing them silently.
    fn native(error: &(impl StructuredError + std::fmt::Display)) -> Self {
        match crate::operation::native_json(error) {
            Ok(fields) => Self {
                message: error.to_string(),
                code: variant_code(error),
                native_cause_json: Some(fields),
            },
            Err(inspection) => Self::host(
                format!("{error}; its fields cannot be inspected: {inspection}"),
                NATIVE_CAUSE_CODE,
            ),
        }
    }

    fn into_js(self) -> JsValue {
        crate::operation::coded_error_with_cause(
            &self.message,
            self.code,
            self.native_cause_json.as_deref(),
        )
    }
}

/// The variant code of a structured native error.
fn variant_code(error: &dyn StructuredError) -> &'static str {
    struct Top(Option<&'static str>);
    impl ErrorVisitor<'_> for Top {
        fn variant(&mut self, code: &'static str) {
            self.0.get_or_insert(code);
        }
        fn value(&mut self, _: Option<&'static str>, _: ErrorValue<'_>) {}
        fn begin_list(&mut self, _: Option<&'static str>, _: usize) {}
        fn end_list(&mut self) {}
        fn begin_record(&mut self, _: Option<&'static str>, _: &'static str) {}
        fn end_record(&mut self) {}
    }
    let mut top = Top(None);
    error.visit(&mut top);
    top.0.unwrap_or("purrdf-wasm-fixed-state")
}

/// A parameter the field's type requires.
fn need<T>(field: &WireField, value: Option<T>, parameter: &'static str) -> Result<T, Refusal> {
    value.ok_or_else(|| {
        Refusal::native(&Boundary::Declaration {
            field,
            missing: Some(parameter),
        })
    })
}

fn kind(field: &mut WireField) -> Result<KindSpec, Refusal> {
    let unit = field.unit.take();
    Ok(match field.kind.as_str() {
        "unsigned" => KindSpec::Unsigned {
            bits: need(field, field.bits, "bits")?,
        },
        "signed" => KindSpec::Signed {
            bits: need(field, field.bits, "bits")?,
        },
        "scaled" => KindSpec::Scaled {
            bits: need(field, field.bits, "bits")?,
            signed: need(field, field.signed, "signed")?,
            exponent: need(field, field.exponent, "exponent")?,
            unit: need(field, unit, "unit")?,
        },
        "boolean" => KindSpec::Boolean,
        "enum" => KindSpec::Enum {
            bits: need(field, field.bits, "bits")?,
            dictionary: need(field, field.dictionary, "dictionary")?,
        },
        "bytes" => KindSpec::Bytes {
            length: need(field, field.length, "length")?,
        },
        "reference" => KindSpec::Reference {
            bits: need(field, field.bits, "bits")?,
            table: need(field, field.table, "table")?,
        },
        "presence" => KindSpec::Presence {
            of: need(field, field.of, "of")?,
        },
        _ => {
            return Err(Refusal::native(&Boundary::Declaration {
                field,
                missing: None,
            }));
        }
    })
}

/// Read the declaration document: at most [`DECLARATION_LIMIT`] bytes of
/// JSON with unique member names, under the default nesting limit.
fn read_declaration(declaration: &str) -> Result<WireLayout, Refusal> {
    use json::record::FromJson as _;
    if declaration.len() > DECLARATION_LIMIT {
        return Err(Refusal::native(&Boundary::DeclarationSize(
            declaration.len(),
        )));
    }
    let limits = json::Limits {
        unique_members: true,
        ..json::Limits::DEFAULT
    };
    let document = json::read_slice(declaration.as_bytes(), limits)
        .map_err(|error| Refusal::native(&error))?;
    WireLayout::from_json(&document).map_err(|error| Refusal::native(&error))
}

/// Compile a JSON declaration into a canonical image.
pub(crate) fn compile(declaration: &str) -> Result<StateImage, Refusal> {
    let wire = read_declaration(declaration)?;
    let mut resident = Resident;
    let mut memory = Memory::new(&mut resident);
    let mut fields = Vec::new();
    let mut placements = Vec::new();
    memory
        .reserve(&mut fields, wire.fields.len())
        .map_err(|cause| Refusal::native(&cause))?;
    memory
        .reserve(&mut placements, wire.fields.len())
        .map_err(|cause| Refusal::native(&cause))?;
    for mut field in wire.fields {
        let kind = kind(&mut field)?;
        placements.push(PlacementSpec {
            field: field.id,
            bit_offset: field.bit_offset,
            stride_bits: field.stride_bits,
            big_endian: field.big_endian,
        });
        fields.push(FieldSpec {
            id: field.id,
            name: field.name,
            kind,
            count: field.count,
        });
    }
    let spec = LayoutSpec {
        schema: SchemaSpec {
            fields,
            records: wire.records,
            dictionaries: wire.dictionaries,
            tables: memory
                .try_map(wire.tables, |table, memory| {
                    Ok::<_, StorageError>(TableSpec {
                        id: table.id,
                        name: table.name,
                        values: memory.try_map(table.values, |value, _| {
                            Ok::<_, StorageError>(value.into_bytes())
                        })?,
                    })
                })
                .map_err(|cause| Refusal::native(&cause))?,
        },
        physical: PhysicalSpec {
            size: wire.size,
            placements,
            reserved: wire.reserved,
        },
    };
    let layout = Layout::compile_shared(spec).map_err(|error| Refusal::native(&error))?;
    StateImage::new(layout, InstanceId([0; 16])).map_err(|error| Refusal::native(&error))
}

/// Read an unsigned 64-bit host value: a `BigInt` in range or a safe
/// nonnegative integral `number`.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the number is checked to be a safe nonnegative integer first"
)]
fn host_unsigned(name: &str, value: &JsValue) -> Result<u64, Refusal> {
    let refused = || {
        Refusal::native(&Boundary::Integer {
            name,
            signed: false,
            value: HostValue::capture(value),
        })
    };
    if value.is_bigint() {
        return u64::try_from(value.clone()).map_err(|_| refused());
    }
    const MAX_SAFE: f64 = 9_007_199_254_740_991.0;
    match value.as_f64() {
        Some(number) if number.fract() == 0.0 && (0.0..=MAX_SAFE).contains(&number) => {
            Ok(number as u64)
        }
        _ => Err(refused()),
    }
}

/// Read a signed 64-bit host value: a `BigInt` in range or a safe integral
/// `number`.
#[allow(
    clippy::cast_possible_truncation,
    reason = "the number is checked to be a safe integer first"
)]
fn host_signed(name: &str, value: &JsValue) -> Result<i64, Refusal> {
    let refused = || {
        Refusal::native(&Boundary::Integer {
            name,
            signed: true,
            value: HostValue::capture(value),
        })
    };
    if value.is_bigint() {
        return i64::try_from(value.clone()).map_err(|_| refused());
    }
    const MAX_SAFE: f64 = 9_007_199_254_740_991.0;
    match value.as_f64() {
        Some(number) if number.fract() == 0.0 && number.abs() <= MAX_SAFE => Ok(number as i64),
        _ => Err(refused()),
    }
}

fn host_field(value: &JsValue) -> Result<u32, Refusal> {
    let id = host_unsigned("field", value)?;
    u32::try_from(id).map_err(|_| Refusal::native(&Boundary::Identifier(id)))
}

/// Copy image bytes into storage admitted by `memory`. The copy is reserved
/// before any byte is written, so a refusal leaves no partial copy behind.
fn copy_image<S: Admission + ?Sized>(
    bytes: &[u8],
    memory: &mut Memory<'_, S>,
) -> Result<Vec<u8>, StorageError> {
    let mut copy = Vec::new();
    memory.reserve(&mut copy, bytes.len())?;
    copy.extend_from_slice(bytes);
    Ok(copy)
}

/// A compiled fixed layout and one canonical image of it.
#[wasm_bindgen]
#[derive(Debug)]
pub struct FixedState {
    image: StateImage,
}

impl FixedState {
    fn access(&self, field: &JsValue, index: &JsValue) -> Result<(FieldRef, u64), Refusal> {
        let field = self
            .image
            .layout()
            .field(host_field(field)?)
            .map_err(|error| Refusal::native(&error))?;
        Ok((field, host_unsigned("index", index)?))
    }

    /// Refuse a field of another kind before its absence is considered, so a
    /// getter of the wrong kind never answers `undefined`.
    fn require_kind(
        &self,
        field: FieldRef,
        name: &str,
        admitted: impl FnOnce(Kind) -> bool,
    ) -> Result<(), Refusal> {
        let info = self
            .image
            .layout()
            .describe(field)
            .map_err(|error| Refusal::native(&error))?;
        if admitted(info.kind) {
            Ok(())
        } else {
            Err(Refusal::native(&Boundary::Kind {
                expected: name,
                actual: AccessError::KindMismatch {
                    field: info.id,
                    kind: info.kind.name(),
                },
            }))
        }
    }

    fn store(&mut self, field: &JsValue, index: &JsValue, value: Value<'_>) -> Result<(), JsValue> {
        let (field, index) = self.access(field, index).map_err(Refusal::into_js)?;
        self.image
            .write(field, index, Some(value))
            .map_err(|error: AccessError| Refusal::native(&error).into_js())
    }
}

#[wasm_bindgen]
impl FixedState {
    /// Compile a JSON layout declaration and allocate a canonical image.
    ///
    /// # Errors
    /// Throws an `Error` whose `code` names the refusal of a malformed
    /// declaration or an invalid layout.
    #[wasm_bindgen(constructor)]
    pub fn new(declaration: &str) -> Result<Self, JsValue> {
        compile(declaration)
            .map(|image| Self { image })
            .map_err(Refusal::into_js)
    }

    /// The layout pin as lowercase hexadecimal.
    #[wasm_bindgen(getter, js_name = layoutPin)]
    #[must_use]
    pub fn layout_pin(&self) -> String {
        self.image.layout().pins().layout.to_string()
    }

    /// A copy of the image bytes, reserved through the fallible allocator.
    ///
    /// # Errors
    /// Throws an `Error` whose `code` is `layout-storage` when the copy cannot
    /// be admitted. The image is unchanged.
    pub fn bytes(&self) -> Result<Vec<u8>, JsValue> {
        copy_image(self.image.as_bytes(), &mut Memory::new(&mut Resident))
            .map_err(|error| Refusal::native(&AccessError::Storage(error)).into_js())
    }

    /// Read an unsigned element as a `BigInt`, or `undefined` when absent.
    ///
    /// # Errors
    /// Throws for a lossy host value, an unknown field, an index past the
    /// count or a field of another kind.
    #[wasm_bindgen(js_name = getUnsigned)]
    pub fn get_unsigned(&self, field: &JsValue, index: &JsValue) -> Result<JsValue, JsValue> {
        let (field, index) = self.access(field, index).map_err(Refusal::into_js)?;
        self.require_kind(field, "unsigned", |kind| {
            matches!(kind, Kind::Unsigned { .. })
        })
        .map_err(Refusal::into_js)?;
        match self.image.read(field, index) {
            Ok(Some(Value::Unsigned(value))) => Ok(JsValue::from(value)),
            Ok(_) => Ok(JsValue::UNDEFINED),
            Err(error) => Err(Refusal::native(&error).into_js()),
        }
    }

    /// Read a signed element as a `BigInt`, or `undefined` when absent.
    ///
    /// # Errors
    /// Throws for a lossy host value, an unknown field, an index past the
    /// count or a field of another kind.
    #[wasm_bindgen(js_name = getSigned)]
    pub fn get_signed(&self, field: &JsValue, index: &JsValue) -> Result<JsValue, JsValue> {
        let (field, index) = self.access(field, index).map_err(Refusal::into_js)?;
        self.require_kind(field, "signed", |kind| matches!(kind, Kind::Signed { .. }))
            .map_err(Refusal::into_js)?;
        match self.image.read(field, index) {
            Ok(Some(Value::Signed(value))) => Ok(JsValue::from(value)),
            Ok(_) => Ok(JsValue::UNDEFINED),
            Err(error) => Err(Refusal::native(&error).into_js()),
        }
    }

    /// Write an unsigned element from a `BigInt` or safe `number`.
    ///
    /// # Errors
    /// Throws for a lossy host value or the native write refusal; the image
    /// is unchanged.
    #[wasm_bindgen(js_name = setUnsigned)]
    pub fn set_unsigned(
        &mut self,
        field: &JsValue,
        index: &JsValue,
        value: &JsValue,
    ) -> Result<(), JsValue> {
        let value = host_unsigned("value", value).map_err(Refusal::into_js)?;
        self.store(field, index, Value::Unsigned(value))
    }

    /// Write a signed element from a `BigInt` or safe `number`.
    ///
    /// # Errors
    /// Throws for a lossy host value or the native write refusal; the image
    /// is unchanged.
    #[wasm_bindgen(js_name = setSigned)]
    pub fn set_signed(
        &mut self,
        field: &JsValue,
        index: &JsValue,
        value: &JsValue,
    ) -> Result<(), JsValue> {
        let value = host_signed("value", value).map_err(Refusal::into_js)?;
        self.store(field, index, Value::Signed(value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use purrdf_lex::allocation::Ceiling;

    /// An export is admitted in full or refused whole: a copy that fits a
    /// ceiling is returned, and one that exceeds the ceiling is refused.
    #[test]
    fn an_export_that_exceeds_storage_is_refused_whole() {
        let bytes = [7_u8; 64];
        let fits = copy_image(&bytes, &mut Memory::new(&mut Ceiling(64))).expect("admitted");
        assert_eq!(fits, bytes);
        let refused = copy_image(&bytes, &mut Memory::new(&mut Ceiling(63)));
        assert!(matches!(refused, Err(StorageError::AdmissionFailed)));
    }

    /// A valid JSON declaration compiles, and each refusal carries the
    /// public `code` JavaScript callers match: `json-document` for text that
    /// is not one JSON document, `json-record-decode` for a document the
    /// declaration records cannot read, and the declaration code for a
    /// declaration over the size limit or one that misses a parameter its
    /// field type needs.
    #[test]
    fn a_json_declaration_compiles_or_is_refused_with_its_code() {
        let valid = r#"{"size": 8, "fields": [
            {"id": 1, "name": "total", "type": "unsigned", "bits": 64, "bit_offset": 0}]}"#;
        let image = compile(valid).expect("a valid declaration");
        assert_eq!(image.layout().size(), 8);
        let truncated = &valid[..valid.len() - 1];
        assert_eq!(
            compile(truncated).expect_err("not one document").code,
            "json-document"
        );
        let wrong_type = valid.replacen('8', "\"8\"", 1);
        assert_eq!(
            compile(&wrong_type)
                .expect_err("size is not an integer")
                .code,
            "json-record-decode"
        );
        let at_limit = format!("{valid}{}", " ".repeat(DECLARATION_LIMIT - valid.len()));
        assert_eq!(at_limit.len(), DECLARATION_LIMIT);
        compile(&at_limit).expect("a declaration at the limit");
        let over_limit = format!("{at_limit} ");
        assert_eq!(
            compile(&over_limit).expect_err("over the limit").code,
            SPEC_CODE
        );
        let missing = r#"{"size": 8, "fields": [
            {"id": 1, "name": "total", "type": "unsigned", "bit_offset": 0}]}"#;
        assert_eq!(compile(missing).expect_err("no width").code, SPEC_CODE);
        let overlapping = r#"{"size": 8, "fields": [
            {"id": 1, "name": "total", "type": "unsigned", "bits": 64, "bit_offset": 0},
            {"id": 2, "name": "flag", "type": "boolean", "bit_offset": 3}]}"#;
        let overlap = compile(overlapping).expect_err("overlap");
        assert_eq!(overlap.code, "layout-overlap");
        let fields = overlap
            .native_cause_json
            .expect("a native refusal keeps its structured fields");
        assert!(fields.contains("\"bit\""), "{fields}");
        let fields = compile(missing)
            .expect_err("no width")
            .native_cause_json
            .unwrap();
        for name in ["field", "unsigned", "missing-parameter", "bits"] {
            assert!(fields.contains(name), "{fields}");
        }
        let unknown = compile(&valid.replace("unsigned", "other")).expect_err("unknown type");
        assert!(unknown.native_cause_json.unwrap().contains("unknown-type"));
    }
}
