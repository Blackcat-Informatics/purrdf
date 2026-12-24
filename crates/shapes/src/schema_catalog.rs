// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Validated, deterministic access to a compiled JSON Schema definition catalog.
//!
//! Each emitter applies its own language checks to the same closed definitions.

use std::sync::Arc;

use purrdf_iri::json_pointer::JsonPointer;

use crate::json_model::{Object, Value, ValueKind};

use crate::json_schema::CompiledSchema;

/// A compiled JSON Schema violates the catalog input or reference constraints.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SchemaCatalogError {
    /// The compiled input is not an object.
    RootType,
    /// The root has no object of definitions.
    DefinitionsType,
    /// A nested schema is neither an object nor a boolean.
    SchemaType {
        /// Location of the invalid schema.
        path: String,
    },
    /// The keyword would change reference resolution in a closed package.
    ReferenceScope {
        /// Location of the containing schema.
        path: String,
        /// Original keyword.
        keyword: &'static str,
    },
    /// A keyword has the wrong JSON container type.
    Container {
        /// Location of the containing schema.
        path: String,
        /// Original keyword.
        keyword: &'static str,
        /// Required JSON kind.
        expected: &'static str,
    },
    /// A schema reference is not a string.
    ReferenceType {
        /// JSON Pointer to the reference.
        path: String,
    },
    /// A reference does not directly select a local definition.
    OpenReference {
        /// JSON Pointer to the reference.
        path: String,
        /// Original reference spelling.
        reference: String,
    },
    /// A local reference selects an absent definition.
    MissingDefinition {
        /// JSON Pointer to the reference.
        path: String,
        /// Decoded definition name.
        key: String,
    },

    /// The bounded JSON reader refused the document.
    Json(purrdf_lex::json::Error),
    /// The original document exceeds the input allowance.
    InputBytes {
        /// Source byte count.
        actual: usize,
        /// Maximum permitted byte count.
        limit: usize,
    },
    /// The catalog contains more definitions than permitted.
    Definitions {
        /// Number of definitions.
        actual: usize,
        /// Maximum permitted definitions.
        limit: usize,
    },
    /// The JSON reader cannot represent the requested node bound.
    NodeBound(usize),
}

impl std::fmt::Display for SchemaCatalogError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use purrdf_lex::json::ErrorKind;
        match self {
            Self::RootType => f.write_str("CompiledSchema.schema_json root must be a JSON object"),
            Self::DefinitionsType => {
                f.write_str("CompiledSchema.schema_json must contain an object-valued `$defs`")
            }
            Self::SchemaType { path } => {
                write!(f, "{path} must be an object or boolean JSON Schema")
            }
            Self::ReferenceScope {
                path,
                keyword: "$id",
            } => write!(f, "{path}/$id cannot rebase a closed generated package"),
            Self::ReferenceScope { path, keyword } => write!(
                f,
                "{path}/{keyword} cannot be translated to a closed generated package"
            ),
            Self::Container {
                path,
                keyword,
                expected,
            } => write!(f, "{path}/{keyword} must be an {expected}"),
            Self::ReferenceType { path } => write!(f, "{path} must be a string"),
            Self::OpenReference { path, reference } => write!(
                f,
                "{path} is external or not a direct #/$defs reference: {reference:?}"
            ),
            Self::MissingDefinition { path, key } => {
                write!(f, "{path} targets missing $defs key {key:?}")
            }
            Self::InputBytes { actual, limit } => write!(
                f,
                "CompiledSchema.schema_json uses {actual} bytes; limit is {limit}"
            ),
            Self::Definitions { actual, limit } => write!(
                f,
                "CompiledSchema contains {actual} definitions; limit is {limit}"
            ),
            Self::NodeBound(_) => f.write_str("JSON node bound cannot be represented"),
            Self::Json(error) => {
                if error.storage_error().is_some() {
                    return error.fmt(f);
                }
                let at = error.offset();
                match error.kind() {
                    ErrorKind::Depth { limit } => write!(
                        f,
                        "JSON nesting limit {limit}: input exceeds depth limit at byte {at}"
                    ),
                    ErrorKind::Values { limit } => {
                        write!(f, "more than {limit} JSON nodes at byte {at}")
                    }
                    ErrorKind::StringBytes { limit } => {
                        write!(f, "JSON string longer than {limit} bytes at byte {at}")
                    }
                    _ => write!(f, "CompiledSchema.schema_json is not valid JSON: {error}"),
                }
            }
        }
    }
}

purrdf_hash::error_sources!(SchemaCatalogError, patterns Self::Json(error) => error,);
purrdf_lex::variant_from!(SchemaCatalogError { Json(purrdf_lex::json::Error) });

impl purrdf_hash::error::StructuredError for SchemaCatalogError {
    purrdf_hash::error_visit! {

        RootType => "schema-catalog-root-type" {},
        DefinitionsType => "schema-catalog-definitions-type" {},
        SchemaType {path} => "schema-catalog-schema-type" {"path" => Text(path)},
        ReferenceScope {path, keyword} => "schema-catalog-reference-scope" {"path" => Text(path), "keyword" => Code(keyword)},
        Container {path, keyword, expected} => "schema-catalog-container" {"path" => Text(path), "keyword" => Code(keyword), "expected" => Code(expected)},
        ReferenceType { path } => "schema-catalog-reference-type" { "path" => Text(path) },
        OpenReference { path, reference } => "schema-catalog-open-reference" { "path" => Text(path), "reference" => Text(reference) },
        MissingDefinition { path, key } => "schema-catalog-missing-definition" { "path" => Text(path), "key" => Text(key) },
        Json(cause) => "schema-catalog-json" { "cause" => Cause(cause) },
        InputBytes { actual, limit } => "schema-catalog-input-bytes" {
            "actual" => ByteCount(*actual as u128), "limit" => ByteCount(*limit as u128),
        },
        Definitions { actual, limit } => "schema-catalog-definitions" {
            "actual" => Unsigned(*actual as u128), "limit" => Unsigned(*limit as u128),
        },
        NodeBound(limit) => "schema-catalog-node-bound" { "limit" => Unsigned(*limit as u128) },
    }
}

/// A schema emitter refused a declaration, a value or an output artifact.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SchemaEmissionError {
    /// An expression exceeds the nesting limit.
    Depth {
        /// Emitter name.
        surface: &'static str,
        /// Original JSON pointer or artifact path.
        path: String,
        /// Observed nesting depth.
        depth: usize,
        /// Inclusive limit.
        limit: usize,
    },
    /// An artifact exceeds the bound derived from its input.
    Emitted {
        /// Kind of generated artifact.
        artifact: &'static str,
        /// Number of input bytes.
        input: usize,
        /// Number of generated bytes.
        output: usize,
        /// Inclusive limit in bytes.
        limit: usize,
    },
    /// An individual artifact exceeds its byte limit.
    ArtifactBytes {
        /// Original JSON pointer or artifact path.
        path: String,
        /// Number of bytes in the offered artifact.
        attempted: usize,
        /// Inclusive limit in bytes.
        limit: usize,
    },
    /// Adding the artifact would overflow the package byte counter.
    ByteOverflow {
        /// Original JSON pointer or artifact path.
        path: String,
        /// Accepted quantity before insertion in bytes.
        current: usize,
        /// Number of bytes in the offered artifact.
        attempted: usize,
    },
    /// Adding the artifact would exceed the package byte limit.
    OutputBytes {
        /// Original JSON pointer or artifact path.
        path: String,
        /// Accepted quantity before insertion in bytes.
        current: usize,
        /// Number of bytes in the offered artifact.
        attempted: usize,
        /// Total bytes including the offered artifact.
        total: usize,
        /// Inclusive limit in bytes.
        limit: usize,
    },
    /// A new artifact would exceed the package count limit.
    ArtifactCount {
        /// Original JSON pointer or artifact path.
        path: String,
        /// Accepted quantity before insertion.
        current: usize,
        /// Inclusive limit.
        limit: usize,
    },
    /// An artifact path is already present.
    Duplicate {
        /// Original JSON pointer or artifact path.
        path: String,
    },
    /// An artifact path lies outside the package.
    Outside {
        /// Original JSON pointer or artifact path.
        path: String,
        /// Package root.
        package: String,
    },
    /// The fallback scalar uses a built-in name.
    Builtin {
        /// Original name.
        name: String,
    },
    /// A name is reserved, malformed or too long.
    GraphqlName {
        /// Configuration or declaration field.
        label: &'static str,
        /// Original name.
        name: String,
        /// Inclusive limit in bytes.
        limit: usize,
    },
    /// The requested source definition is absent.
    Definition {
        /// Original name.
        name: String,
    },
    /// A JSON value exceeds the nesting limit.
    ValueDepth {
        /// Observed nesting depth.
        depth: usize,
        /// Inclusive limit.
        limit: usize,
    },
    /// A JSON value exceeds the codec byte limit.
    ValueBytes {
        /// Number of bytes in the encoded value.
        actual: usize,
        /// Inclusive limit in bytes.
        limit: usize,
    },
    /// The npm package name falls outside the supported syntax.
    PackageName {
        /// Original name.
        name: String,
    },
    /// A required documentation field contains no visible text.
    BlankProse {
        /// Emitter name.
        surface: &'static str,
        /// Configuration or declaration field.
        label: &'static str,
        /// Original documentation.
        value: String,
    },
    /// Documentation contains a forbidden control character.
    ProseControl {
        /// Emitter name.
        surface: &'static str,
        /// Configuration or declaration field.
        label: &'static str,
        /// Original documentation.
        value: String,
        /// Byte offset in the original documentation.
        at: usize,
        /// Rejected character.
        character: char,
    },
    /// Storage refused retention of a diagnostic field.
    Storage(purrdf_lex::allocation::StorageError),
}
impl std::fmt::Display for SchemaEmissionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Depth {
                surface,
                path,
                limit,
                ..
            } => write!(
                f,
                "{surface} schema expression at {path} exceeds depth {limit}"
            ),
            Self::Emitted {
                artifact,
                input,
                output,
                limit,
            } => write!(
                f,
                "generated {artifact} uses {output} bytes, more than the {limit}-byte bound for a {input}-byte compiled schema"
            ),
            Self::ArtifactBytes {
                path,
                attempted,
                limit,
            } => write!(
                f,
                "Pydantic artifact {path:?} uses {attempted} bytes; limit is {limit}"
            ),
            Self::ByteOverflow { .. } => {
                f.write_str("Pydantic artifact bytes exceed the platform usize range")
            }
            Self::OutputBytes { total, limit, .. } => {
                write!(f, "Pydantic artifacts use {total} bytes; limit is {limit}")
            }
            Self::ArtifactCount { limit, .. } => {
                write!(f, "Pydantic package exceeds the {limit}-artifact limit")
            }
            Self::Duplicate { path } => write!(
                f,
                "Pydantic artifact path {path:?} was emitted more than once"
            ),
            Self::Outside { path, package } => write!(
                f,
                "Pydantic artifact path {path:?} is outside package {package:?}"
            ),
            Self::Builtin { name } => write!(
                f,
                "GraphQL fallback scalar name {name:?} collides with a built-in GraphQL type"
            ),
            Self::GraphqlName { label, name, limit } => write!(
                f,
                "GraphQL {label} {name:?} must be a non-introspection GraphQL Name no longer than {limit} bytes"
            ),
            Self::Definition { name } => write!(f, "unknown GraphQL source definition {name:?}"),
            Self::ValueDepth { limit, .. } => write!(f, "GraphQL JSON value exceeds depth {limit}"),
            Self::ValueBytes { limit, .. } => {
                write!(f, "GraphQL JSON value exceeds the {limit}-byte codec limit")
            }
            Self::PackageName { name } => write!(
                f,
                "TypeScript package name {name:?} is not a conservative lowercase npm package name"
            ),
            Self::BlankProse { surface, label, .. } => write!(
                f,
                "{surface} {label} must be caller-supplied non-whitespace text"
            ),
            Self::ProseControl { surface, label, .. } => write!(
                f,
                "{surface} {label} contains an unsupported control character"
            ),
            Self::Storage(cause) => cause.fmt(f),
        }
    }
}
purrdf_lex::variant_from!(SchemaEmissionError { Storage(purrdf_lex::allocation::StorageError) });
purrdf_hash::error_sources!(SchemaEmissionError,patterns Self::Storage(cause)=>cause,);
impl purrdf_hash::error::StructuredError for SchemaEmissionError {
    purrdf_hash::error_visit! {
        Depth { surface, path, depth, limit } => "schema-emitter-depth" {
            "surface" => Code(surface),
            "path" => Text(path),
            "depth" => Unsigned(*depth as u128),
            "limit" => Unsigned(*limit as u128),
        },
        Emitted { artifact, input, output, limit } => "schema-emitter-emitted" {
            "artifact" => Code(artifact),
            "input" => ByteCount(*input as u128),
            "output" => ByteCount(*output as u128),
            "limit" => ByteCount(*limit as u128),
        },
        ArtifactBytes { path, attempted, limit } => "schema-emitter-artifact-bytes" {
            "path" => Text(path),
            "attempted" => ByteCount(*attempted as u128),
            "limit" => ByteCount(*limit as u128),
        },
        ByteOverflow { path, current, attempted } => "schema-emitter-byte-overflow" {
            "path" => Text(path),
            "current" => ByteCount(*current as u128),
            "attempted" => ByteCount(*attempted as u128),
        },
        OutputBytes { path, current, attempted, total, limit } => "schema-emitter-output-bytes" {
            "path" => Text(path),
            "current" => ByteCount(*current as u128),
            "attempted" => ByteCount(*attempted as u128),
            "total" => ByteCount(*total as u128),
            "limit" => ByteCount(*limit as u128),
        },
        ArtifactCount { path, current, limit } => "schema-emitter-artifact-count" {
            "path" => Text(path),
            "current" => Unsigned(*current as u128),
            "limit" => Unsigned(*limit as u128),
        },
        Duplicate { path } => "schema-emitter-duplicate" {
            "path" => Text(path),
        },
        Outside { path, package } => "schema-emitter-outside" {
            "path" => Text(path),
            "package" => Text(package),
        },
        Builtin { name } => "schema-emitter-builtin" {
            "name" => Text(name),
        },
        GraphqlName { label, name, limit } => "schema-emitter-graphql-name" {
            "label" => Code(label),
            "name" => Text(name),
            "limit" => ByteCount(*limit as u128),
        },
        Definition { name } => "schema-emitter-definition" {
            "name" => Text(name),
        },
        ValueDepth { depth, limit } => "schema-emitter-value-depth" {
            "depth" => Unsigned(*depth as u128),
            "limit" => Unsigned(*limit as u128),
        },
        ValueBytes { actual, limit } => "schema-emitter-value-bytes" {
            "actual" => ByteCount(*actual as u128),
            "limit" => ByteCount(*limit as u128),
        },
        PackageName { name } => "schema-emitter-package-name" {
            "name" => Text(name),
        },
        BlankProse { surface, label, value } => "schema-emitter-blank-prose" {
            "surface" => Code(surface),
            "label" => Code(label),
            "value" => Text(value),
        },
        ProseControl { surface, label, value, at, character } => "schema-emitter-prose-control" {
            "surface" => Code(surface),
            "label" => Code(label),
            "value" => Text(value),
            "at" => ByteCount(*at as u128),
            "character" => Character(*character),
        },
        Storage(cause) => "schema-emitter-storage" {"cause" => Cause(cause)},
    }
}

pub(crate) fn normalize_prose(
    surface: &'static str,
    label: &'static str,
    value: String,
) -> Result<String, SchemaEmissionError> {
    if value.trim().is_empty() {
        return Err(SchemaEmissionError::BlankProse {
            surface,
            label,
            value,
        });
    }
    if let Some((at, character)) = value
        .char_indices()
        .find(|(_, ch)| ch.is_control() && !matches!(*ch, '\n' | '\r' | '\t'))
    {
        return Err(SchemaEmissionError::ProseControl {
            surface,
            label,
            value,
            at,
            character,
        });
    }
    Ok(value.replace("\r\n", "\n").replace('\r', "\n"))
}

/// Emitter-local diagnostics and the shared catalog failure stay distinct.
macro_rules! catalog_emitter_error {
    ($(#[$meta:meta])* pub struct $name:ident;) => {
        $(#[$meta])*
        #[non_exhaustive]
        pub enum $name {
            /// A message with no accompanying native operands.
            Detail(String),
            /// The shared schema catalog refused the input.
            Catalog($crate::SchemaCatalogError),
            /// Native emission constraint and the original operands.
            Emission($crate::SchemaEmissionError),
            /// Reverse conversion of a verified package failed.
            Import {
                /// Source language of the package.
                language: &'static str,
                /// Original importer refusal.
                cause: Box<$crate::SchemaImportError>,
            },
            /// Storage refused retention of an importer error.
            Storage(purrdf_lex::allocation::StorageError),
        }

        impl $name {
            /// An emitter-specific refusal with a verbatim message.
            pub fn new(detail: impl Into<String>) -> Self {
                Self::Detail(detail.into())
            }

            fn import(language:&'static str,cause:$crate::SchemaImportError)->Self{
                purrdf_lex::allocation::Memory::new(&mut purrdf_lex::allocation::Resident)
                    .boxed(cause)
                    .map_or_else(Self::Storage,|cause|Self::Import{language,cause})
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                match self {
                    Self::Detail(detail) => f.write_str(detail),
                    Self::Catalog(cause) => cause.fmt(f),
                    Self::Emission(cause) => cause.fmt(f),
                    Self::Import{language,cause}=>write!(f,"{language} package import: {cause}"),
                    Self::Storage(cause)=>cause.fmt(f),
                }
            }
        }

        purrdf_lex::variant_from!($name { Catalog($crate::SchemaCatalogError),Emission($crate::SchemaEmissionError), Storage(purrdf_lex::allocation::StorageError) });
        purrdf_hash::error_sources!($name, patterns
            Self::Catalog(cause) => cause,
            Self::Emission(cause) => cause,
            Self::Import{cause,..}=>cause.as_ref(),
            Self::Storage(cause)=>cause,
        );

        impl purrdf_hash::error::StructuredError for $name {
            fn visit<'e>(&'e self, visitor: &mut dyn purrdf_hash::error::ErrorVisitor<'e>) {
                use purrdf_hash::error::ErrorValue;
                match self {
                    Self::Detail(detail) => {
                        visitor.variant(concat!("message-", stringify!($name)));
                        visitor.value(Some("detail"), ErrorValue::Message(detail));
                    }
                    Self::Emission(cause) => {
                        visitor.variant(concat!("emission-",stringify!($name)));
                        visitor.value(Some("cause"),ErrorValue::Cause(cause));
                    }
                    Self::Catalog(cause) => {
                        visitor.variant(concat!("catalog-", stringify!($name)));
                        visitor.value(Some("cause"), ErrorValue::Cause(cause));
                    }
                    Self::Import{language,cause}=>{
                        visitor.variant(concat!("import-",stringify!($name)));
                        visitor.value(Some("language"),ErrorValue::Code(language));
                        visitor.value(Some("cause"),ErrorValue::Cause(cause.as_ref()));
                    }
                    Self::Storage(cause)=>{
                        visitor.variant(concat!("storage-",stringify!($name)));
                        visitor.value(Some("cause"),ErrorValue::Cause(cause));
                    }
                }
            }
        }
    };
}

pub(crate) use catalog_emitter_error;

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
        let document = parse_bounded_document(source, limits)?;
        let mut root =
            crate::json_model::into_object(document).map_err(|_| SchemaCatalogError::RootType)?;
        let definitions = root
            .remove("$defs")
            .and_then(|value| crate::json_model::into_object(value).ok())
            .ok_or(SchemaCatalogError::DefinitionsType)?;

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
    if input.len() > limits.input_bytes {
        return Err(SchemaCatalogError::InputBytes {
            actual: input.len(),
            limit: limits.input_bytes,
        });
    }
    let mut document = purrdf_lex::json::read_with(
        input,
        purrdf_lex::json::Limits {
            max_depth: limits.depth.min(crate::limits::MAX_SCHEMA_DEPTH),
            max_values: u64::try_from(limits.nodes)
                .map_err(|_| SchemaCatalogError::NodeBound(limits.nodes))?,
            max_string_bytes: limits.string_bytes,
            unique_members: true,
        },
    )?;
    document.sort_keys();
    Ok(document)
}

fn validate_definition_limit(
    definitions: usize,
    limits: SchemaCatalogLimits,
) -> Result<(), SchemaCatalogError> {
    if definitions > limits.definitions {
        return Err(SchemaCatalogError::Definitions {
            actual: definitions,
            limit: limits.definitions,
        });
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
            Err(SchemaCatalogError::SchemaType {
                path: path.to_string(),
            })
        };
    };

    for keyword in ["$dynamicRef", "$recursiveRef", "$id"] {
        if object.contains_key(keyword) {
            return Err(SchemaCatalogError::ReferenceScope {
                path: path.to_string(),
                keyword,
            });
        }
    }

    if let Some(reference) = object.get("$ref") {
        let reference = reference
            .as_str()
            .ok_or_else(|| SchemaCatalogError::ReferenceType {
                path: format!("{path}/$ref"),
            })?;
        let key = reference_key(reference).ok_or_else(|| SchemaCatalogError::OpenReference {
            path: format!("{path}/$ref"),
            reference: reference.to_owned(),
        })?;
        // The catalog reader rejects duplicate keys and sorts every object
        // before validation. A reference should not scan the entire catalog.
        if purrdf_lex::assoc::get_sorted(definitions.members(), key.as_str()).is_none() {
            return Err(SchemaCatalogError::MissingDefinition {
                path: format!("{path}/$ref"),
                key,
            });
        }
    }

    for keyword in schema_map_keywords() {
        if let Some(children) = object.get(keyword) {
            let children = children
                .as_object()
                .ok_or_else(|| SchemaCatalogError::Container {
                    path: path.to_string(),
                    keyword,
                    expected: "object",
                })?;
            for (key, child) in children {
                validate_schema(child, definitions, &path.child(keyword).child(key))?;
            }
        }
    }
    for keyword in schema_array_keywords() {
        if let Some(children) = object.get(keyword) {
            let children = children
                .as_array()
                .ok_or_else(|| SchemaCatalogError::Container {
                    path: path.to_string(),
                    keyword,
                    expected: "array",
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
        use purrdf_hash::error::ErrorValue;
        use purrdf_testkit::error_capture::Capture;
        let closed = json!({"$defs":{"Holder":{"$ref":"#/$defs/Missing"},"Missing":{}}});
        CompiledSchemaCatalog::parse(&compiled(&closed)).expect("local target exists");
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
            if expected == "targets missing $defs key" {
                let refusal = Capture::read(&error);
                assert_eq!(refusal.code, "schema-catalog-missing-definition");
                assert!(matches!(
                    refusal.field("path"),
                    ErrorValue::Text("#/$defs/Holder/properties/ex:value/$ref")
                ));
                assert!(matches!(refusal.field("key"), ErrorValue::Text("Missing")));
            }
        }

        for keyword in ["$dynamicRef", "$recursiveRef"] {
            let schema = json!({ "$defs": { "Holder": { (keyword): "#/$defs/Holder" } } });
            let error = CompiledSchemaCatalog::parse(&compiled(&schema))
                .expect_err("open reference must fail");
            let refusal = Capture::read(&error);
            assert!(matches!(
                refusal.field("path"),
                ErrorValue::Text("#/$defs/Holder")
            ));
            assert!(matches!(refusal.field("keyword"), ErrorValue::Code(name) if name == keyword));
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
            assert!(matches!(
                Capture::read(&error).field("keyword"),
                ErrorValue::Code("$id")
            ));
            assert!(
                error
                    .to_string()
                    .contains("$id cannot rebase a closed generated package"),
                "{error}"
            );
        }
    }

    /// Storage refusal inside a JSON read stays distinct from malformed syntax.
    #[test]
    fn catalog_preserves_reader_storage_and_offset() {
        use purrdf_hash::error::ErrorValue;
        use purrdf_lex::allocation::{Ceiling, Memory};
        use purrdf_lex::json::{Limits, Reader};
        use purrdf_testkit::error_capture::Capture;
        let mut reader = Reader::new(r#"{"$defs":{}}"#, Limits::default());
        let refused = reader
            .read_value_with_memory(&mut Memory::new(&mut Ceiling(0)))
            .expect_err("the object needs storage");
        let error = SchemaCatalogError::from(refused);
        assert_eq!(error.to_string(), refused.to_string());
        let json = Capture::read(&error).child("cause");
        assert!(
            matches!(json.field("offset"), ErrorValue::ByteCount(at) if at == refused.offset() as u128)
        );
        let kind = json.child("kind");
        assert_eq!(kind.code, "json-storage");
        assert_eq!(kind.child("cause").code, "storage-admission-failed");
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
            let refusal = CompiledSchemaCatalog::parse_with_limits(&fixture, limits)
                .expect_err("one-over limit must fail");
            match refusal {
                SchemaCatalogError::InputBytes { actual, limit } => {
                    assert_eq!(
                        (actual, limit),
                        (fixture.schema_json.len(), limits.input_bytes)
                    );
                }
                SchemaCatalogError::Definitions { actual, limit } => {
                    assert_eq!((actual, limit), (1, limits.definitions));
                }
                SchemaCatalogError::Json(error) => {
                    use purrdf_lex::json::ErrorKind;
                    match error.kind() {
                        ErrorKind::Values { limit } => assert_eq!(limit, 3),
                        ErrorKind::StringBytes { limit } => assert_eq!(limit, 10),
                        ErrorKind::Depth { limit } => assert_eq!(limit, 2),
                        other => panic!("unexpected reader refusal {other:?}"),
                    }
                }
                other => panic!("unexpected catalog refusal {other}"),
            }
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
