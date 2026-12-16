// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Validated, deterministic access to a compiled JSON Schema definition catalog.
//!
//! Each emitter applies its own language checks to the same closed definitions.

use std::sync::Arc;

use purrdf_iri::json_pointer::JsonPointer;

use crate::json_model::{Object, Value, ValueKind};

use crate::json_schema::CompiledSchema;

purrdf_lex::message_error! {
    /// A compiled JSON Schema violates the catalog input or reference constraints.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct SchemaCatalogError;
}

/// An immutable snapshot of the validated definitions and their exact JSON source.
///
/// Parse once to emit several languages. Each emission still checks its own
/// language constraints. Editing the original schema does not change this snapshot.
/// Drop the catalog to release any storage no longer shared with a package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledSchemaCatalog {
    definitions: Arc<Object>,
    pub(crate) source: Arc<str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SchemaCatalogLimits {
    pub(crate) input_bytes: usize,
    pub(crate) definitions: usize,
    pub(crate) depth: usize,
    pub(crate) nodes: usize,
    pub(crate) string_bytes: usize,
}

impl SchemaCatalogLimits {
    /// Every JSON value and definition consumes at least one source byte, and
    /// decoding an escape never grows a string beyond its source byte count.
    pub(crate) const fn for_source(bytes: usize) -> Self {
        Self {
            input_bytes: bytes,
            definitions: bytes,
            depth: crate::limits::MAX_SCHEMA_DEPTH,
            nodes: bytes,
            string_bytes: bytes,
        }
    }
}

/// Standalone emission owns the parsed definitions but borrows the source
/// until a package needs to retain it. Repeated emission borrows both.
pub(crate) enum EmissionInput<'a> {
    Standalone {
        definitions: Object,
        source: &'a str,
    },
    Shared(&'a CompiledSchemaCatalog),
}

impl<'a> EmissionInput<'a> {
    pub(crate) fn standalone(compiled: &'a CompiledSchema) -> Result<Self, SchemaCatalogError> {
        let source = compiled.schema_json.as_str();
        let definitions = CompiledSchemaCatalog::parse_definitions(
            source,
            SchemaCatalogLimits::for_source(source.len()),
        )?;
        Ok(Self::Standalone {
            definitions,
            source,
        })
    }

    pub(crate) fn definitions(&self) -> &Object {
        match self {
            Self::Standalone { definitions, .. } => definitions,
            Self::Shared(catalog) => catalog.definitions(),
        }
    }

    pub(crate) fn source(&self) -> &str {
        match self {
            Self::Standalone { source, .. } => source,
            Self::Shared(catalog) => &catalog.source,
        }
    }

    pub(crate) fn retained_source(&self) -> Arc<str> {
        match self {
            Self::Standalone { source, .. } => Arc::from(*source),
            Self::Shared(catalog) => Arc::clone(&catalog.source),
        }
    }

    pub(crate) fn into_catalog(self) -> CompiledSchemaCatalog {
        match self {
            Self::Standalone {
                definitions,
                source,
            } => CompiledSchemaCatalog {
                definitions: Arc::new(definitions),
                source: Arc::from(source),
            },
            Self::Shared(catalog) => catalog.clone(),
        }
    }
}

impl CompiledSchemaCatalog {
    /// Parse the JSON under resource limits and retain its exact source.
    ///
    /// Schema and reference checks apply only inside `$defs`. Each emitter
    /// checks its own constraints. Reverse import can still reject the
    /// document, for example when a root reference has no target.
    ///
    /// # Errors
    ///
    /// Returns [`SchemaCatalogError`] for malformed or excessively nested
    /// JSON, duplicate members, a missing or invalid `$defs` object, or
    /// invalid schemas or references within its definitions.
    pub fn parse(compiled: &CompiledSchema) -> Result<Self, SchemaCatalogError> {
        Self::parse_with_limits(
            compiled,
            SchemaCatalogLimits::for_source(compiled.schema_json.len()),
        )
    }

    pub(crate) fn parse_with_limits(
        compiled: &CompiledSchema,
        limits: SchemaCatalogLimits,
    ) -> Result<Self, SchemaCatalogError> {
        let definitions = Self::parse_definitions(&compiled.schema_json, limits)?;
        Ok(Self {
            definitions: Arc::new(definitions),
            source: Arc::from(compiled.schema_json.as_str()),
        })
    }

    /// Revalidate the retained bytes independently for verified import.
    pub(crate) fn reparse(source: &Arc<str>) -> Result<Self, SchemaCatalogError> {
        let definitions =
            Self::parse_definitions(source, SchemaCatalogLimits::for_source(source.len()))?;
        Ok(Self {
            definitions: Arc::new(definitions),
            source: Arc::clone(source),
        })
    }

    fn parse_definitions(
        source: &str,
        limits: SchemaCatalogLimits,
    ) -> Result<Object, SchemaCatalogError> {
        if source.len() > limits.input_bytes {
            return Err(SchemaCatalogError::new(format!(
                "CompiledSchema.schema_json uses {} bytes; limit is {}",
                source.len(),
                limits.input_bytes
            )));
        }
        let document = parse_bounded_document(source, limits)?;
        let mut root = crate::json_model::into_object(document).map_err(|_| {
            SchemaCatalogError::new("CompiledSchema.schema_json root must be a JSON object")
        })?;
        let definitions = root
            .remove("$defs")
            .and_then(|value| crate::json_model::into_object(value).ok())
            .ok_or_else(|| {
                SchemaCatalogError::new(
                    "CompiledSchema.schema_json must contain an object-valued `$defs`",
                )
            })?;

        validate_definition_limit(definitions.len(), limits)?;

        for (key, definition) in &definitions {
            validate_schema(definition, &definitions, &definition_path(key))?;
        }

        Ok(definitions)
    }

    pub(crate) fn definitions(&self) -> &Object {
        &self.definitions
    }

    pub(crate) fn definition(&self, key: &str) -> Option<&Value> {
        purrdf_lex::assoc::get_sorted(self.definitions.members(), key)
    }
}

fn invalid_json_error(error: &purrdf_lex::json::Error) -> SchemaCatalogError {
    SchemaCatalogError::new(format!(
        "CompiledSchema.schema_json is not valid JSON: {error}"
    ))
}

/// Read the catalog document under `limits`, refusing a repeated member name
/// (RFC 7493 §2.3): a schema whose `$defs` named one definition twice would
/// otherwise mean whichever copy a reader happened to keep.
///
/// `limits.depth` counts open arrays and objects (the root is one) and is
/// capped at the shared schema depth ceiling.
fn parse_bounded_document(
    input: &str,
    limits: SchemaCatalogLimits,
) -> Result<Value, SchemaCatalogError> {
    use purrdf_lex::json::ErrorKind;

    if input.len() > limits.input_bytes {
        return Err(SchemaCatalogError::new(format!(
            "JSON input exceeds byte limit {}",
            limits.input_bytes
        )));
    }
    let mut document = purrdf_lex::json::read_with(
        input,
        purrdf_lex::json::Limits {
            max_depth: limits.depth.min(crate::limits::MAX_SCHEMA_DEPTH),
            max_values: u64::try_from(limits.nodes)
                .map_err(|_| SchemaCatalogError::new("JSON node bound cannot be represented"))?,
            max_string_bytes: limits.string_bytes,
            unique_members: true,
        },
    )
    .map_err(|error| {
        let at = error.offset();
        match error.kind() {
            ErrorKind::Depth { limit } => SchemaCatalogError::new(format!(
                "JSON nesting limit {limit}: input exceeds depth limit at byte {at}"
            )),
            ErrorKind::Values { limit } => {
                SchemaCatalogError::new(format!("more than {limit} JSON nodes at byte {at}"))
            }
            ErrorKind::StringBytes { limit } => SchemaCatalogError::new(format!(
                "JSON string longer than {limit} bytes at byte {at}"
            )),
            _ => invalid_json_error(&error),
        }
    })?;
    document.sort_keys();
    Ok(document)
}

fn validate_definition_limit(
    definitions: usize,
    limits: SchemaCatalogLimits,
) -> Result<(), SchemaCatalogError> {
    if definitions > limits.definitions {
        return Err(SchemaCatalogError::new(format!(
            "CompiledSchema contains {definitions} definitions; limit is {}",
            limits.definitions
        )));
    }

    Ok(())
}

pub(crate) fn definition_path(key: &str) -> SchemaPath {
    SchemaPath::root().child("$defs").child(key)
}

pub(crate) fn reference_key(reference: &str) -> Option<String> {
    let encoded = reference.strip_prefix("#/$defs/")?;
    if encoded.contains('/') {
        return None;
    }
    purrdf_iri::json_pointer::unescape_token(encoded).map(std::borrow::Cow::into_owned)
}

/// An RFC 6901 reference token escaped for a `#/$defs/…` pointer.
pub(crate) use purrdf_iri::json_pointer::escape_token as pointer_escape;

/// A location inside a schema document, held as its unescaped reference
/// tokens.
///
/// It is written as `#` followed by the RFC 6901 spelling of its tokens: the
/// form every schema projection reports a location in. A member name holding
/// `/` or `~` stays one token, escaped only when the location is written.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct SchemaPath(JsonPointer);

impl SchemaPath {
    /// The location of the whole document, written `#`.
    pub(crate) const fn root() -> Self {
        Self(JsonPointer::root())
    }

    /// This location extended by the member name `token`.
    pub(crate) fn child(&self, token: impl AsRef<str>) -> Self {
        Self(self.0.child(token.as_ref()))
    }

    /// This location's reference tokens in order.
    pub(crate) fn tokens(&self) -> &[String] {
        self.0.tokens()
    }

    /// This location as a loss-ledger subject: its reference tokens in order.
    pub(crate) fn to_loss_subject(&self) -> purrdf_core::LossSubject {
        purrdf_core::LossSubject::Pointer(self.0.tokens().to_vec())
    }

    /// This location extended by the array index `index`.
    pub(crate) fn child_index(&self, index: usize) -> Self {
        Self(self.0.child_index(index))
    }
}

/// The loss subject the schema location written `#/...` names.
#[cfg(test)]
pub(crate) fn pointer_subject(location: &str) -> purrdf_core::LossSubject {
    let pointer = location
        .strip_prefix('#')
        .expect("a schema location starts with #");
    purrdf_core::LossSubject::parse_pointer(pointer).expect("a schema location is pointer text")
}

/// The pointer tokens of a loss subject; `None` when it is not a pointer.
#[cfg(test)]
pub(crate) const fn pointer_tokens(subject: &purrdf_core::LossSubject) -> Option<&[String]> {
    match subject {
        purrdf_core::LossSubject::Pointer(tokens) => Some(tokens.as_slice()),
        _ => None,
    }
}

impl std::fmt::Display for SchemaPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "#{}", self.0)
    }
}

pub(crate) const fn schema_map_keywords() -> &'static [&'static str] {
    &[
        "$defs",
        "properties",
        "patternProperties",
        "dependentSchemas",
    ]
}

pub(crate) const fn schema_array_keywords() -> &'static [&'static str] {
    &["allOf", "anyOf", "oneOf", "prefixItems"]
}

pub(crate) const fn schema_single_keywords() -> &'static [&'static str] {
    &[
        "items",
        "additionalItems",
        "unevaluatedItems",
        "additionalProperties",
        "unevaluatedProperties",
        "propertyNames",
        "contains",
        "not",
        "if",
        "then",
        "else",
        "contentSchema",
    ]
}

fn validate_schema(
    value: &Value,
    definitions: &Object,
    path: &SchemaPath,
) -> Result<(), SchemaCatalogError> {
    let Value::Object(object) = value else {
        return if value.is_boolean() {
            Ok(())
        } else {
            Err(SchemaCatalogError::new(format!(
                "{path} must be an object or boolean JSON Schema"
            )))
        };
    };

    for keyword in ["$dynamicRef", "$recursiveRef"] {
        if object.contains_key(keyword) {
            return Err(SchemaCatalogError::new(format!(
                "{path}/{keyword} cannot be translated to a closed generated package"
            )));
        }
    }

    if object.contains_key("$id") {
        return Err(SchemaCatalogError::new(format!(
            "{path}/$id cannot rebase a closed generated package"
        )));
    }

    if let Some(reference) = object.get("$ref") {
        let reference = reference
            .as_str()
            .ok_or_else(|| SchemaCatalogError::new(format!("{path}/$ref must be a string")))?;
        let key = reference_key(reference).ok_or_else(|| {
            SchemaCatalogError::new(format!(
                "{path}/$ref is external or not a direct #/$defs reference: {reference:?}"
            ))
        })?;
        // The catalog reader rejects duplicate keys and sorts every object
        // before validation. A reference should not scan the entire catalog.
        if purrdf_lex::assoc::get_sorted(definitions.members(), key.as_str()).is_none() {
            return Err(SchemaCatalogError::new(format!(
                "{path}/$ref targets missing $defs key {key:?}"
            )));
        }
    }

    for keyword in schema_map_keywords() {
        if let Some(children) = object.get(keyword) {
            let children = children.as_object().ok_or_else(|| {
                SchemaCatalogError::new(format!("{path}/{keyword} must be an object"))
            })?;
            for (key, child) in children {
                validate_schema(child, definitions, &path.child(keyword).child(key))?;
            }
        }
    }
    for keyword in schema_array_keywords() {
        if let Some(children) = object.get(keyword) {
            let children = children.as_array().ok_or_else(|| {
                SchemaCatalogError::new(format!("{path}/{keyword} must be an array"))
            })?;
            for (index, child) in children.iter().enumerate() {
                validate_schema(child, definitions, &path.child(keyword).child_index(index))?;
            }
        }
    }
    for keyword in schema_single_keywords() {
        if let Some(child) = object.get(keyword) {
            validate_schema(child, definitions, &path.child(keyword))?;
        }
    }
    Ok(())
}

/// Whether `keyword` is a JSON Schema 2020-12 annotation-only keyword: a core
/// identifier or comment (`$schema`, `$id`, `$anchor`, `$dynamicAnchor`,
/// `$vocabulary`, `$comment`), a Meta-Data vocabulary keyword (2020-12 Validation
/// §9), or an `x-` extension. None of them constrains an instance, so a projection
/// may skip them without changing what a schema accepts.
pub(crate) fn is_annotation_keyword(keyword: &str) -> bool {
    keyword.starts_with("x-")
        || matches!(
            keyword,
            "$schema"
                | "$id"
                | "$anchor"
                | "$dynamicAnchor"
                | "$vocabulary"
                | "$comment"
                | "title"
                | "description"
                | "default"
                | "examples"
                | "deprecated"
                | "readOnly"
                | "writeOnly"
        )
}

/// Whether `keyword` is an assertion or applicator keyword of JSON Schema 2020-12
/// (Core §10, Validation §6–§8) or the `additionalItems` its predecessors used. A
/// key that is neither this nor [`is_annotation_keyword`] is an assertion a
/// schema-language projection cannot see, and must refuse rather than drop.
pub(crate) fn known_schema_keyword(keyword: &str) -> bool {
    matches!(
        keyword,
        "$ref"
            | "$defs"
            | "type"
            | "enum"
            | "const"
            | "allOf"
            | "anyOf"
            | "oneOf"
            | "not"
            | "if"
            | "then"
            | "else"
            | "properties"
            | "required"
            | "patternProperties"
            | "additionalProperties"
            | "dependentRequired"
            | "dependentSchemas"
            | "propertyNames"
            | "minProperties"
            | "maxProperties"
            | "items"
            | "prefixItems"
            | "additionalItems"
            | "contains"
            | "minContains"
            | "maxContains"
            | "uniqueItems"
            | "minItems"
            | "maxItems"
            | "unevaluatedItems"
            | "unevaluatedProperties"
            | "minimum"
            | "maximum"
            | "exclusiveMinimum"
            | "exclusiveMaximum"
            | "multipleOf"
            | "minLength"
            | "maxLength"
            | "pattern"
            | "format"
            | "contentEncoding"
            | "contentMediaType"
            | "contentSchema"
    )
}

/// Normalise an emitted source text's tail to exactly one newline, the single
/// convention every schema-language projection's output follows.
pub(crate) fn finish_text(mut text: String) -> String {
    while text.ends_with("\n\n") {
        text.pop();
    }
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json_model::json;
    use ::purrdf_rdf::loss::LossLedger;

    fn compiled(schema: &Value) -> CompiledSchema {
        CompiledSchema {
            schema_json: crate::json_model::write_compact(schema),
            openapi_json: "{}\n".to_owned(),
            losses: LossLedger::new(),
        }
    }

    /// Both catalog readers, bounded and unbounded, give every schema number the value
    /// its decimal spells: the witnesses are numbers a reader that is not correctly
    /// rounded (or the x87's double-rounded fast path) reads as a neighbour.
    #[test]
    fn catalog_numbers_are_correctly_rounded() {
        use purrdf_xsd::ieee::reference as soft;

        let mut lexicals = soft::misread_decimals(30);
        lexicals.extend(soft::x87_fast_path_decimals(30));
        let properties = lexicals
            .iter()
            .enumerate()
            .map(|(index, lexical)| format!(r#""ex:v{index}":{{"minimum":{lexical}}}"#))
            .collect::<Vec<_>>()
            .join(",");
        let fixture = CompiledSchema {
            schema_json: format!(r#"{{"$defs":{{"Probe":{{"properties":{{{properties}}}}}}}}}"#),
            openapi_json: "{}\n".to_owned(),
            losses: LossLedger::new(),
        };
        let limits = SchemaCatalogLimits {
            input_bytes: fixture.schema_json.len(),
            definitions: 1,
            depth: 8,
            nodes: 1_000,
            string_bytes: 1_000,
        };
        for catalog in [
            CompiledSchemaCatalog::parse(&fixture).expect("unbounded"),
            CompiledSchemaCatalog::parse_with_limits(&fixture, limits).expect("bounded"),
        ] {
            let properties = &catalog.definitions()["Probe"]["properties"];
            for (index, lexical) in lexicals.iter().enumerate() {
                let correct: f64 = lexical.parse().expect("decimal");
                assert_eq!(
                    properties[format!("ex:v{index}").as_str()]["minimum"]
                        .as_f64()
                        .map(f64::to_bits),
                    Some(correct.to_bits()),
                    "{lexical}"
                );
            }
        }
    }

    #[test]
    fn catalog_exposes_sorted_validated_definitions() {
        let schema = json!({
            "$defs": {
                "Zulu": true,
                "Alpha": {
                    "properties": {
                        "ex:target": { "$ref": "#/$defs/path~1with~0token" },
                        "$ref": { "type": "string" },
                        "ex:data": { "enum": [{ "$ref": "ordinary data" }] }
                    }
                },
                "path/with~token": false
            }
        });
        let catalog = CompiledSchemaCatalog::parse(&compiled(&schema)).expect("valid catalog");
        assert_eq!(
            catalog
                .definitions()
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["Alpha", "Zulu", "path/with~token"]
        );
        assert_eq!(
            reference_key("#/$defs/path~1with~0token").as_deref(),
            Some("path/with~token")
        );
        assert_eq!(
            definition_path("path/with~token").to_string(),
            "#/$defs/path~1with~0token"
        );
    }

    #[test]
    fn catalog_rejects_malformed_documents_and_schema_values() {
        for (schema_json, expected) in [
            ("not json", "is not valid JSON"),
            ("[]", "root must be a JSON object"),
            ("{}", "must contain an object-valued `$defs`"),
            (r#"{"$defs":[]}"#, "must contain an object-valued `$defs`"),
            (
                r#"{"$defs":{"Broken":7}}"#,
                "#/$defs/Broken must be an object or boolean JSON Schema",
            ),
        ] {
            let error = CompiledSchemaCatalog::parse(&CompiledSchema {
                schema_json: schema_json.to_owned(),
                openapi_json: "{}\n".to_owned(),
                losses: LossLedger::new(),
            })
            .expect_err("fixture must fail");
            assert!(error.to_string().contains(expected), "{error}");
        }
    }

    #[test]
    fn catalog_rejects_open_or_malformed_references_at_their_locations() {
        for (reference, expected) in [
            (json!("#/$defs/Missing"), "targets missing $defs key"),
            (
                json!("https://example.org/schema"),
                "is external or not a direct",
            ),
            (json!("#/$defs/path/child"), "is external or not a direct"),
            (json!("#/$defs/bad~2escape"), "is external or not a direct"),
            (json!(7), "must be a string"),
        ] {
            let schema = json!({
                "$defs": {
                    "Holder": {
                        "properties": { "ex:value": { "$ref": reference } }
                    }
                }
            });
            let error =
                CompiledSchemaCatalog::parse(&compiled(&schema)).expect_err("reference must fail");
            assert!(
                error
                    .to_string()
                    .contains("#/$defs/Holder/properties/ex:value/$ref"),
                "{error}"
            );
            assert!(error.to_string().contains(expected), "{error}");
        }

        for keyword in ["$dynamicRef", "$recursiveRef"] {
            let schema = json!({ "$defs": { "Holder": { (keyword): "#/$defs/Holder" } } });
            let error = CompiledSchemaCatalog::parse(&compiled(&schema))
                .expect_err("open reference must fail");
            assert!(error.to_string().contains(keyword), "{error}");
        }

        for schema in [
            json!({
                "$defs": {
                    "Holder": {
                        "$id": "nested.json",
                        "$ref": "#/$defs/Target"
                    },
                    "Target": true
                }
            }),
            json!({
                "$defs": {
                    "Holder": {
                        "properties": {
                            "nested": {
                                "$id": "nested.json",
                                "$ref": "#/$defs/Target"
                            }
                        }
                    },
                    "Target": true
                }
            }),
        ] {
            let error = CompiledSchemaCatalog::parse(&compiled(&schema))
                .expect_err("resource rebasing must fail");
            assert!(
                error
                    .to_string()
                    .contains("$id cannot rebase a closed generated package"),
                "{error}"
            );
        }
    }

    #[test]
    fn bounded_catalog_accepts_limits_and_rejects_each_one_over() {
        let fixture = compiled(&json!({ "$defs": { "A": { "description": "xy" } } }));
        let accepted = SchemaCatalogLimits {
            input_bytes: fixture.schema_json.len(),
            definitions: 1,
            depth: 3,
            nodes: 4,
            string_bytes: 11,
        };
        CompiledSchemaCatalog::parse_with_limits(&fixture, accepted).expect("exact boundaries");

        for limits in [
            SchemaCatalogLimits {
                input_bytes: fixture.schema_json.len() - 1,
                ..accepted
            },
            SchemaCatalogLimits {
                definitions: 0,
                ..accepted
            },
            SchemaCatalogLimits {
                depth: 2,
                ..accepted
            },
            SchemaCatalogLimits {
                nodes: 3,
                ..accepted
            },
            SchemaCatalogLimits {
                string_bytes: 10,
                ..accepted
            },
        ] {
            CompiledSchemaCatalog::parse_with_limits(&fixture, limits)
                .expect_err("one-over limit must fail");
        }
    }

    #[test]
    fn bounded_parser_rejects_structural_limits_before_malformed_tail() {
        let cases = [
            (
                r#"{"$defs":{"A":{"description":"xy"}} trailing"#,
                SchemaCatalogLimits {
                    input_bytes: 1_024,
                    definitions: 10,
                    depth: 10,
                    nodes: 3,
                    string_bytes: 100,
                },
                "more than 3 JSON nodes",
            ),
            (
                r#"{"$defs":{"longer": trailing"#,
                SchemaCatalogLimits {
                    input_bytes: 1_024,
                    definitions: 10,
                    depth: 10,
                    nodes: 10,
                    string_bytes: 5,
                },
                "JSON string longer than 5 bytes",
            ),
            (
                r#"{"$defs":{"A":{"properties":{"x":{ trailing"#,
                SchemaCatalogLimits {
                    input_bytes: 1_024,
                    definitions: 10,
                    depth: 3,
                    nodes: 10,
                    string_bytes: 100,
                },
                "JSON nesting limit 3",
            ),
        ];
        for (schema_json, limits, expected) in cases {
            let error = CompiledSchemaCatalog::parse_with_limits(
                &CompiledSchema {
                    schema_json: schema_json.to_owned(),
                    openapi_json: "{}\n".to_owned(),
                    losses: LossLedger::new(),
                },
                limits,
            )
            .expect_err("construction limit must fire before the malformed suffix");
            assert!(error.to_string().contains(expected), "{error}");
            assert!(!error.to_string().contains("not valid JSON"), "{error}");
        }
    }

    #[test]
    fn bounded_parser_rejects_decoded_duplicate_keys() {
        let limits = SchemaCatalogLimits {
            input_bytes: 100,
            definitions: 100,
            depth: 10,
            nodes: 100,
            string_bytes: 100,
        };
        assert!(parse_bounded_document(r#"{"a":1,"\u0061":2}"#, limits).is_err());
        assert!(parse_bounded_document(r#"{"a":1,"\u0062":2}"#, limits).is_ok());
    }

    #[test]
    fn bounded_parser_matches_the_unbounded_reader() {
        for source in [
            "null",
            "true",
            "-9223372036854775808",
            "18446744073709551615",
            "1.25e-7",
            r#""escaped\nvalue""#,
            r#"[null,true,-1,2.5,"x"]"#,
            r#"{"a":2,"nested":{"items":[false,"z"]}}"#,
        ] {
            let expected = purrdf_lex::json::read(source).expect("JSON fixture");
            let actual = parse_bounded_document(
                source,
                SchemaCatalogLimits {
                    input_bytes: source.len(),
                    definitions: 100,
                    depth: 10,
                    nodes: 100,
                    string_bytes: 100,
                },
            )
            .expect("bounded parser accepts the same JSON value");
            assert_eq!(actual, expected, "{source}");
        }
    }
}
