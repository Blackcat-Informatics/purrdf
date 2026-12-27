// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use super::{MAX_SCHEMA_DEPTH, MAX_STRING_BYTES, Object, SchemaPath, Value};
use purrdf_lex::allocation::{Memory, Resident, StorageError};
use std::{borrow::Cow, sync::OnceLock};

/// A malformed, ambiguous, unsupported-resource, or internally inconsistent
/// schema import request. Native loss evidence is retained beside its presentation.
#[derive(Debug, Clone)]
pub struct SchemaImportError(SchemaImportFailure);

#[derive(Debug, Clone)]
enum SchemaImportFailure {
    Preparation {
        cause: crate::PreparationRefusal,
        rendered: OnceLock<String>,
    },
    Storage {
        cause: StorageError,
        rendered: OnceLock<String>,
    },
    Context {
        detail: String,
        cause: Option<Box<SchemaImportCause>>,
    },
    Json {
        cause: purrdf_lex::json::Error,
        rendered: OnceLock<String>,
    },
}

#[derive(Debug, Clone)]
pub(super) enum SchemaImportCause {
    Input {
        path: String,
        rule: &'static str,
        actual: Option<Value>,
    },
    Members {
        path: String,
        rule: &'static str,
        names: Vec<String>,
    },
    Duplicate {
        path: String,
        index: usize,
        count: usize,
        value: Value,
    },
    Disagreement {
        path: String,
        rule: &'static str,
        left: Value,
        right: Value,
    },
    MissingShared {
        key: String,
    },
    Dialect {
        supplied: String,
    },
    Reference {
        path: String,
        reference: String,
        missing: Option<String>,
    },
    Limit {
        path: String,
        dimension: SchemaLimit,
        actual: u128,
        limit: usize,
    },
    Expansion {
        path: String,
        key: String,
        dimension: &'static str,
        requested: usize,
        remaining: usize,
        limit: usize,
    },
    Identity {
        role: &'static str,
        iri: String,
        path: String,
        previous: String,
        required: Option<String>,
    },
    Datatype {
        role: &'static str,
        value: String,
        cause: purrdf_iri::IriError,
    },
    Pattern {
        path: String,
        pattern: String,
        cause: purrdf_core::xsd_regex::Ecma262Error,
    },
    Loss(::purrdf_rdf::LossSoundnessError),
    Namespace {
        path: String,
        role: &'static str,
        identity: String,
        cause: crate::NamespaceError,
    },
    UnknownType {
        path: String,
        kind: String,
    },
}

#[derive(Debug, Clone, Copy)]
pub(super) enum SchemaLimit {
    Depth,
    ReferenceDepth,
    NodeCount,
    StringBytes,
    MemberBytes,
}

impl SchemaImportError {
    pub(super) fn json(cause: purrdf_lex::json::Error) -> Self {
        Self(SchemaImportFailure::Json {
            cause,
            rendered: OnceLock::new(),
        })
    }

    /// An authored schema-import refusal with verbatim presentation.
    pub fn new(detail: impl Into<String>) -> Self {
        Self(SchemaImportFailure::Context {
            detail: detail.into(),
            cause: None,
        })
    }

    /// The original human-readable context. Native failures cache it on demand.
    #[must_use]
    pub fn detail(&self) -> &str {
        match &self.0 {
            SchemaImportFailure::Context { detail, .. } => detail,
            SchemaImportFailure::Json { rendered, .. }
            | SchemaImportFailure::Preparation { rendered, .. }
            | SchemaImportFailure::Storage { rendered, .. } => {
                rendered.get_or_init(|| self.to_string())
            }
        }
    }

    fn native_cause(&self) -> Option<&(dyn thin_rust_error::NativeError + 'static)> {
        match &self.0 {
            SchemaImportFailure::Context { cause, .. } => {
                let cause = cause.as_deref()?;
                Some(match cause {
                    SchemaImportCause::UnknownType { .. }
                    | SchemaImportCause::Input { .. }
                    | SchemaImportCause::Members { .. }
                    | SchemaImportCause::Duplicate { .. }
                    | SchemaImportCause::Disagreement { .. }
                    | SchemaImportCause::MissingShared { .. }
                    | SchemaImportCause::Identity { .. }
                    | SchemaImportCause::Reference { .. }
                    | SchemaImportCause::Dialect { .. }
                    | SchemaImportCause::Limit { .. }
                    | SchemaImportCause::Expansion { .. } => return None,
                    SchemaImportCause::Datatype { cause, .. } => cause as _,
                    SchemaImportCause::Pattern { cause, .. } => cause as _,
                    SchemaImportCause::Loss(cause) => cause as _,
                    SchemaImportCause::Namespace { cause, .. } => cause as _,
                })
            }
            SchemaImportFailure::Json { cause, .. } => Some(cause),
            SchemaImportFailure::Preparation { cause, .. } => Some(cause),
            SchemaImportFailure::Storage { cause, .. } => Some(cause),
        }
    }

    pub(super) fn retain(
        build: impl FnOnce(
            &mut Memory<'_, Resident>,
        ) -> Result<(String, SchemaImportCause), StorageError>,
    ) -> Self {
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        let context = build(&mut memory).and_then(|(detail, cause)| {
            Ok(SchemaImportFailure::Context {
                detail,
                cause: Some(memory.boxed(cause)?),
            })
        });
        Self(
            context.unwrap_or_else(|cause| SchemaImportFailure::Storage {
                cause,
                rendered: OnceLock::new(),
            }),
        )
    }

    pub(super) fn expected(
        path: &impl std::fmt::Display,
        value: &Value,
        rule: &'static str,
        expected: &str,
    ) -> Self {
        Self::input(
            path,
            rule,
            Some(value),
            format_args!("{path} must be {expected}"),
        )
    }

    pub(super) fn input(
        path: &impl std::fmt::Display,
        rule: &'static str,
        actual: Option<&Value>,
        detail: std::fmt::Arguments<'_>,
    ) -> Self {
        Self::retain(|memory| {
            Ok((
                memory.format(&detail)?,
                SchemaImportCause::Input {
                    path: memory.format(path)?,
                    rule,
                    actual: actual
                        .map(|value| value.clone_with_memory(memory))
                        .transpose()?,
                },
            ))
        })
    }

    pub(super) fn members(
        path: &SchemaPath,
        rule: &'static str,
        object: &Object,
        detail: std::fmt::Arguments<'_>,
    ) -> Self {
        Self::retain(|memory| {
            let mut names = Vec::new();
            for (key, _) in object {
                let name = memory.string(key)?;
                memory.push(&mut names, name)?;
            }
            Ok((
                memory.format(&detail)?,
                SchemaImportCause::Members {
                    path: memory.format(path)?,
                    rule,
                    names,
                },
            ))
        })
    }

    pub(super) fn duplicate(
        path: &SchemaPath,
        values: &[Value],
        index: usize,
        detail: std::fmt::Arguments<'_>,
    ) -> Self {
        Self::retain(|memory| {
            Ok((
                memory.format(&detail)?,
                SchemaImportCause::Duplicate {
                    path: memory.format(path)?,
                    index,
                    count: values.len(),
                    value: values[index].clone_with_memory(memory)?,
                },
            ))
        })
    }

    pub(super) fn disagreement(
        path: &impl std::fmt::Display,
        rule: &'static str,
        left: &Value,
        right: &Value,
        detail: std::fmt::Arguments<'_>,
    ) -> Self {
        Self::retain(|memory| {
            Ok((
                memory.format(&detail)?,
                SchemaImportCause::Disagreement {
                    path: memory.format(path)?,
                    rule,
                    left: left.clone_with_memory(memory)?,
                    right: right.clone_with_memory(memory)?,
                },
            ))
        })
    }

    pub(super) fn dialect(dialect: &str) -> Self {
        Self::retain(|memory| {
            let expected = super::JSON_SCHEMA_DIALECT;
            Ok((
                memory.format(&format_args!(
                    "#/$schema must be {expected:?}, got {dialect:?}"
                ))?,
                SchemaImportCause::Dialect {
                    supplied: memory.string(dialect)?,
                },
            ))
        })
    }

    pub(super) fn reference(
        path: &impl std::fmt::Display,
        reference: &str,
        missing: Option<String>,
        invalid: Option<std::fmt::Arguments<'_>>,
    ) -> Self {
        Self::retain(|memory| {
            let path = memory.format(path)?;
            let detail = if let Some(key) = &missing {
                memory.format(&format_args!("{path} targets missing definition {key:?}"))?
            } else if let Some(invalid) = invalid {
                memory.format(&invalid)?
            } else {
                memory.format(&format_args!(
                    "{path} must be a direct local #/$defs reference, got {reference:?}"
                ))?
            };
            Ok((
                detail,
                SchemaImportCause::Reference {
                    path,
                    reference: memory.string(reference)?,
                    missing,
                },
            ))
        })
    }

    pub(super) fn limit(path: &SchemaPath, dimension: SchemaLimit, actual: u128) -> Self {
        Self::retain(|memory| {
            let path = memory.format(path)?;
            let (limit, detail) = match dimension {
                SchemaLimit::Depth => (
                    MAX_SCHEMA_DEPTH,
                    memory.format(&format_args!(
                        "{path} exceeds the schema nesting limit of {MAX_SCHEMA_DEPTH}"
                    ))?,
                ),
                SchemaLimit::ReferenceDepth => (
                    MAX_SCHEMA_DEPTH,
                    memory.format(&format_args!(
                        "{path} exceeds the reference scan depth limit"
                    ))?,
                ),
                SchemaLimit::NodeCount => {
                    (usize::MAX, memory.string("schema node count overflow")?)
                }
                SchemaLimit::StringBytes => (
                    MAX_STRING_BYTES,
                    memory.format(&format_args!(
                        "{path} string exceeds the {MAX_STRING_BYTES}-byte limit"
                    ))?,
                ),
                SchemaLimit::MemberBytes => (
                    MAX_STRING_BYTES,
                    memory.format(&format_args!(
                        "{path} member name exceeds the {MAX_STRING_BYTES}-byte limit"
                    ))?,
                ),
            };
            Ok((
                detail,
                SchemaImportCause::Limit {
                    path,
                    dimension,
                    actual,
                    limit,
                },
            ))
        })
    }

    pub(super) fn identity(
        role: &'static str,
        iri: &str,
        path: &SchemaPath,
        previous: &SchemaPath,
        required: Option<&str>,
    ) -> Self {
        Self::retain(|memory| {
            let path = memory.format(path)?;
            let previous = memory.format(previous)?;
            let detail = if let Some(key) = required {
                memory.format(&format_args!(
                    "{path} property {key:?} and {previous} resolve to the same {role} IRI {iri:?}"
                ))?
            } else {
                memory.format(&format_args!(
                    "{path} and {previous} resolve to the same {role} IRI {iri:?}"
                ))?
            };
            Ok((
                detail,
                SchemaImportCause::Identity {
                    role,
                    iri: memory.string(iri)?,
                    path,
                    previous,
                    required: required.map(|key| memory.string(key)).transpose()?,
                },
            ))
        })
    }

    pub(super) fn pattern(
        path: &impl std::fmt::Display,
        pattern: Cow<'_, str>,
        cause: purrdf_core::xsd_regex::Ecma262Error,
    ) -> Self {
        Self::retain(|memory| {
            let pattern = match pattern {
                Cow::Owned(text) => text,
                Cow::Borrowed(text) => memory.string(text)?,
            };
            let path = memory.format(path)?;
            let detail = memory.format(&format_args!("cannot import {path}: {cause}"))?;
            Ok((
                detail,
                SchemaImportCause::Pattern {
                    path,
                    pattern,
                    cause,
                },
            ))
        })
    }

    pub(super) fn unknown_type(path: &SchemaPath, kind: &str) -> Self {
        Self::retain(|memory| {
            Ok((
                memory.format(&format_args!(
                    "{path} contains unknown JSON Schema type {kind:?}"
                ))?,
                SchemaImportCause::UnknownType {
                    path: memory.format(path)?,
                    kind: memory.string(kind)?,
                },
            ))
        })
    }

    pub(super) fn with_namespace(
        path: &impl std::fmt::Display,
        role: &'static str,
        identity: &str,
        context: std::fmt::Arguments<'_>,
        cause: crate::NamespaceError,
    ) -> Self {
        Self::retain(|memory| {
            Ok((
                memory.format(&format_args!("{context}: {cause}"))?,
                SchemaImportCause::Namespace {
                    path: memory.format(path)?,
                    role,
                    identity: memory.string(identity)?,
                    cause,
                },
            ))
        })
    }
}

impl From<crate::PreparationRefusal> for SchemaImportError {
    fn from(cause: crate::PreparationRefusal) -> Self {
        Self(SchemaImportFailure::Preparation {
            cause,
            rendered: OnceLock::new(),
        })
    }
}

impl From<::purrdf_rdf::LossSoundnessError<&str>> for SchemaImportError {
    fn from(cause: ::purrdf_rdf::LossSoundnessError<&str>) -> Self {
        Self::retain(|memory| {
            Ok((
                memory.format(&cause)?,
                SchemaImportCause::Loss(cause.try_into_owned_with(|text| memory.string(text))?),
            ))
        })
    }
}

impl PartialEq for SchemaImportError {
    fn eq(&self, other: &Self) -> bool {
        self.detail() == other.detail()
    }
}
impl Eq for SchemaImportError {}

impl std::fmt::Display for SchemaImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            SchemaImportFailure::Context { detail, .. } => f.write_str(detail),
            SchemaImportFailure::Storage { cause, .. } => cause.fmt(f),
            SchemaImportFailure::Preparation { cause, .. } => cause.fmt(f),
            SchemaImportFailure::Json { cause, .. } => {
                if cause.storage_error().is_some() {
                    return cause.fmt(f);
                }
                write!(f, "invalid JSON Schema JSON: {cause}")
            }
        }
    }
}

thin_rust_error::error_sources!(SchemaImportError, native native_cause);

impl thin_rust_error::StructuredError for SchemaImportError {
    fn visit<'e>(&'e self, visitor: &mut dyn thin_rust_error::ErrorVisitor<'e>) {
        use thin_rust_error::ErrorValue;
        match &self.0 {
            SchemaImportFailure::Context { detail, cause } => match cause.as_deref() {
                Some(SchemaImportCause::Dialect { supplied }) => {
                    visitor.variant("schema-import-dialect");
                    visitor.value(Some("path"), ErrorValue::Text("#/$schema"));
                    visitor.value(Some("supplied"), ErrorValue::Text(supplied));
                    visitor.value(
                        Some("expected"),
                        ErrorValue::Identifier(super::JSON_SCHEMA_DIALECT),
                    );
                }
                Some(SchemaImportCause::Reference {
                    path,
                    reference,
                    missing,
                }) => {
                    visitor.variant(if missing.is_some() {
                        "schema-import-missing-definition"
                    } else {
                        "schema-import-invalid-reference"
                    });
                    visitor.value(Some("path"), ErrorValue::Text(path));
                    visitor.value(Some("reference"), ErrorValue::Text(reference));
                    visitor.value(
                        Some("key"),
                        missing
                            .as_deref()
                            .map_or(ErrorValue::Absent, ErrorValue::Text),
                    );
                }
                Some(SchemaImportCause::Limit {
                    path,
                    dimension,
                    actual,
                    limit,
                }) => {
                    visitor.variant(match dimension {
                        SchemaLimit::Depth => "schema-import-depth",
                        SchemaLimit::ReferenceDepth => "schema-import-reference-depth",
                        SchemaLimit::NodeCount => "schema-import-node-count",
                        SchemaLimit::StringBytes => "schema-import-string-bytes",
                        SchemaLimit::MemberBytes => "schema-import-member-bytes",
                    });
                    let amount = if matches!(
                        dimension,
                        SchemaLimit::StringBytes | SchemaLimit::MemberBytes
                    ) {
                        ErrorValue::ByteCount
                    } else {
                        ErrorValue::Unsigned
                    };
                    visitor.value(Some("path"), ErrorValue::Text(path));
                    visitor.value(Some("actual"), amount(*actual));
                    visitor.value(Some("limit"), amount(*limit as u128));
                }
                Some(SchemaImportCause::Expansion {
                    path,
                    key,
                    dimension,
                    requested,
                    remaining,
                    limit,
                }) => {
                    visitor.variant("schema-import-expansion");
                    visitor.value(Some("path"), ErrorValue::Text(path));
                    visitor.value(Some("key"), ErrorValue::Text(key));
                    visitor.value(Some("dimension"), ErrorValue::Code(dimension));
                    visitor.value(Some("requested"), ErrorValue::Unsigned(*requested as u128));
                    visitor.value(Some("remaining"), ErrorValue::Unsigned(*remaining as u128));
                    visitor.value(Some("limit"), ErrorValue::Unsigned(*limit as u128));
                }
                Some(SchemaImportCause::Identity {
                    role,
                    iri,
                    path,
                    previous,
                    required,
                }) => {
                    visitor.variant("schema-import-identity-collision");
                    visitor.value(Some("role"), ErrorValue::Code(role));
                    visitor.value(Some("iri"), ErrorValue::Identifier(iri));
                    visitor.value(Some("path"), ErrorValue::Text(path));
                    visitor.value(Some("previous"), ErrorValue::Text(previous));
                    visitor.value(
                        Some("required"),
                        required
                            .as_deref()
                            .map_or(ErrorValue::Absent, ErrorValue::Text),
                    );
                }
                Some(SchemaImportCause::Datatype { role, value, .. }) => {
                    visitor.variant("schema-import-datatype");
                    visitor.value(Some("role"), ErrorValue::Code(role));
                    visitor.value(Some("value"), ErrorValue::Text(value));
                }
                Some(SchemaImportCause::Pattern { path, pattern, .. }) => {
                    visitor.variant("schema-import-pattern");
                    visitor.value(Some("path"), ErrorValue::Text(path));
                    visitor.value(Some("pattern"), ErrorValue::Text(pattern));
                }
                Some(SchemaImportCause::Input { path, rule, actual }) => {
                    visitor.variant("schema-import-input");
                    visitor.value(Some("path"), ErrorValue::Text(path));
                    visitor.value(Some("rule"), ErrorValue::Code(rule));
                    visitor.value(
                        Some("actual"),
                        actual
                            .as_ref()
                            .map_or(ErrorValue::Absent, |value| ErrorValue::Record(value)),
                    );
                }
                Some(SchemaImportCause::Members { path, rule, names }) => {
                    visitor.variant("schema-import-members");
                    visitor.value(Some("path"), ErrorValue::Text(path));
                    visitor.value(Some("rule"), ErrorValue::Code(rule));
                    visitor.begin_list(Some("names"), names.len());
                    for name in names {
                        visitor.value(None, ErrorValue::Text(name));
                    }
                    visitor.end_list();
                }
                Some(SchemaImportCause::Duplicate {
                    path,
                    index,
                    count,
                    value,
                }) => {
                    visitor.variant("schema-import-duplicate");
                    visitor.value(Some("path"), ErrorValue::Text(path));
                    visitor.value(Some("index"), ErrorValue::Unsigned(*index as u128));
                    visitor.value(Some("count"), ErrorValue::Unsigned(*count as u128));
                    visitor.value(Some("value"), ErrorValue::Record(value));
                }
                Some(SchemaImportCause::Disagreement {
                    path,
                    rule,
                    left,
                    right,
                }) => {
                    visitor.variant("schema-import-disagreement");
                    visitor.value(Some("path"), ErrorValue::Text(path));
                    visitor.value(Some("rule"), ErrorValue::Code(rule));
                    visitor.value(Some("left"), ErrorValue::Record(left));
                    visitor.value(Some("right"), ErrorValue::Record(right));
                }
                Some(SchemaImportCause::MissingShared { key }) => {
                    visitor.variant("schema-import-missing-shared-definition");
                    visitor.value(Some("key"), ErrorValue::Text(key));
                }
                Some(SchemaImportCause::Namespace {
                    path,
                    role,
                    identity,
                    ..
                }) => {
                    visitor.variant("schema-import-namespace");
                    visitor.value(Some("path"), ErrorValue::Text(path));
                    visitor.value(Some("role"), ErrorValue::Code(role));
                    visitor.value(Some("identity"), ErrorValue::Text(identity));
                }
                Some(SchemaImportCause::UnknownType { path, kind }) => {
                    visitor.variant("schema-import-unknown-type");
                    visitor.value(Some("path"), ErrorValue::Text(path));
                    visitor.value(Some("kind"), ErrorValue::Text(kind));
                }
                Some(SchemaImportCause::Loss(_)) => visitor.variant("schema-import-loss"),
                None => {
                    visitor.variant("message-SchemaImportError");
                    visitor.value(Some("detail"), ErrorValue::Message(detail));
                }
            },
            SchemaImportFailure::Storage { .. } => visitor.variant("schema-import-storage"),
            SchemaImportFailure::Preparation { .. } => visitor.variant("schema-import-preparation"),
            SchemaImportFailure::Json { .. } => visitor.variant("schema-import-json"),
        }
        visitor.value(
            Some("cause"),
            self.native_cause()
                .map_or(ErrorValue::Absent, |cause| ErrorValue::Cause(cause)),
        );
    }
}
