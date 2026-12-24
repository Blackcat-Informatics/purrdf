// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Value checks for JSON Schema keywords, including those the projection omits.

use super::{SchemaImportError, SchemaPath, Value, schema_types, validate_nonnegative_integer};
use crate::json_model::ValueKind;
use std::collections::BTreeSet;

pub(super) fn validate_json_keyword_value(
    keyword: &str,
    value: &Value,
    path: &SchemaPath,
) -> Result<(), SchemaImportError> {
    let invalid = |rule: &'static str, expected: &str| {
        Err(SchemaImportError::expected(path, value, rule, expected))
    };
    match keyword {
        "$schema" | "$id" | "$anchor" | "$dynamicAnchor" | "$ref" | "$dynamicRef"
        | "$recursiveRef" | "title" | "description" | "$comment" | "pattern" | "format"
        | "contentEncoding" | "contentMediaType" => {
            if value.is_string() {
                Ok(())
            } else {
                invalid("string", "a string")
            }
        }
        "$recursiveAnchor" | "deprecated" | "readOnly" | "writeOnly" | "uniqueItems" => {
            if value.is_boolean() {
                Ok(())
            } else {
                invalid("boolean", "a boolean")
            }
        }
        "$vocabulary" => {
            let Some(entries) = value.as_object() else {
                return invalid("vocabulary", "an object of IRI-to-boolean entries");
            };
            if entries.values().all(Value::is_boolean) {
                Ok(())
            } else {
                invalid("vocabulary", "an object of IRI-to-boolean entries")
            }
        }
        "$defs" | "properties" | "patternProperties" | "dependentSchemas" => {
            if value.is_object() {
                Ok(())
            } else {
                invalid("schema-map", "an object of schemas")
            }
        }
        "type" => schema_types(value, path).map(|_| ()),
        "enum" => validate_array(value, path, true, true),
        "examples" => {
            if value.is_array() {
                Ok(())
            } else {
                invalid("array", "an array")
            }
        }
        "required" => validate_unique_string_array(value, path),
        "dependentRequired" => {
            let Some(entries) = value.as_object() else {
                return invalid("dependent-required", "an object of unique string arrays");
            };
            for (name, names) in entries {
                validate_unique_string_array(names, &path.child(name))?;
            }
            Ok(())
        }
        "allOf" | "anyOf" | "oneOf" | "prefixItems" => validate_array(value, path, true, false),
        "multipleOf" => {
            if value.as_finite_f64().is_some_and(|number| number > 0.0) {
                Ok(())
            } else {
                invalid("positive-number", "a positive JSON number")
            }
        }
        "maximum" | "exclusiveMaximum" | "minimum" | "exclusiveMinimum" => {
            if value.is_number() {
                Ok(())
            } else {
                invalid("number", "a JSON number")
            }
        }
        "maxLength" | "minLength" | "maxItems" | "minItems" | "maxContains" | "minContains"
        | "maxProperties" | "minProperties" => validate_nonnegative_integer(value, path),
        "additionalProperties"
        | "propertyNames"
        | "items"
        | "additionalItems"
        | "contains"
        | "not"
        | "if"
        | "then"
        | "else"
        | "unevaluatedProperties"
        | "unevaluatedItems"
        | "contentSchema" => {
            if value.is_object() || value.is_boolean() {
                Ok(())
            } else {
                invalid("schema", "an object or boolean schema")
            }
        }
        // `const`, `default`, and unknown extension keywords accept any JSON
        // value. Unknown keywords remain valid annotations under 2020-12 and
        // are ledgered by the importer rather than rejected.
        _ => Ok(()),
    }
}

fn validate_array(
    value: &Value,
    path: &SchemaPath,
    require_nonempty: bool,
    require_unique: bool,
) -> Result<(), SchemaImportError> {
    let values = value
        .as_array()
        .ok_or_else(|| SchemaImportError::expected(path, value, "array", "an array"))?;
    if require_nonempty && values.is_empty() {
        return Err(SchemaImportError::input(
            path,
            "nonempty-array",
            Some(value),
            format_args!("{path} must contain at least one schema"),
        ));
    }
    if require_unique {
        let mut seen = BTreeSet::new();
        for (index, item) in values.iter().enumerate() {
            let canonical = crate::json_model::write_compact(item);
            if !seen.insert(canonical) {
                return Err(SchemaImportError::duplicate(
                    path,
                    values,
                    index,
                    format_args!("{path} must not contain duplicate values"),
                ));
            }
        }
    }
    Ok(())
}

fn validate_unique_string_array(value: &Value, path: &SchemaPath) -> Result<(), SchemaImportError> {
    let values = value.as_array().ok_or_else(|| {
        SchemaImportError::expected(path, value, "string-array", "an array of strings")
    })?;
    let mut seen = BTreeSet::new();
    for (index, value) in values.iter().enumerate() {
        let value = value.as_str().ok_or_else(|| {
            SchemaImportError::expected(
                &format_args!("{path}/{index}"),
                value,
                "string",
                "a string",
            )
        })?;
        if !seen.insert(value) {
            return Err(SchemaImportError::duplicate(
                path,
                values,
                index,
                format_args!("{path} must not contain duplicate strings"),
            ));
        }
    }
    Ok(())
}
