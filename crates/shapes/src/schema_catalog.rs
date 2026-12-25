// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Validated, deterministic access to a compiled JSON Schema definition catalog.
//!
//! Each emitter applies its own language checks to the same closed definitions.

use std::sync::Arc;

use purrdf_iri::json_pointer::JsonPointer;

use crate::json_model::{Object, Value, ValueKind};

use crate::json_schema::CompiledSchema;

mod mismatch;
pub use mismatch::MapDifference;

/// A compiled JSON Schema violates the catalog input or reference constraints.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SchemaCatalogError {
    /// The compiled input is not an object.
    RootType {
        /// Original JSON kind.
        actual: purrdf_lex::json::Kind,
    },
    /// The root has no object of definitions.
    DefinitionsType {
        /// Original JSON kind, absent for a missing definitions member.
        actual: Option<purrdf_lex::json::Kind>,
    },
    /// A nested schema is neither an object nor a boolean.
    SchemaType {
        /// Original JSON kind.
        actual: purrdf_lex::json::Kind,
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
        /// Original JSON kind.
        actual: purrdf_lex::json::Kind,
        /// Location of the containing schema.
        path: String,
        /// Original keyword.
        keyword: &'static str,
        /// Required JSON kind.
        expected: &'static str,
    },
    /// A schema reference is not a string.
    ReferenceType {
        /// Original JSON kind.
        actual: purrdf_lex::json::Kind,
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
            Self::RootType { .. } => {
                f.write_str("CompiledSchema.schema_json root must be a JSON object")
            }
            Self::DefinitionsType { .. } => {
                f.write_str("CompiledSchema.schema_json must contain an object-valued `$defs`")
            }
            Self::SchemaType { path, .. } => {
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
                ..
            } => write!(f, "{path}/{keyword} must be an {expected}"),
            Self::ReferenceType { path, .. } => write!(f, "{path} must be a string"),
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

        RootType {actual} => "schema-catalog-root-type" {"actual"=>Record(actual)},
        DefinitionsType {actual} => "schema-catalog-definitions-type" {"actual"=>Value(actual.as_ref().map_or(purrdf_hash::error::ErrorValue::Absent,|kind| purrdf_hash::error::ErrorValue::Record(kind)))},
        SchemaType {actual, path} => "schema-catalog-schema-type" {"actual"=>Record(actual), "path" => Text(path)},
        ReferenceScope {path, keyword} => "schema-catalog-reference-scope" {"path" => Text(path), "keyword" => Code(keyword)},
        Container {actual, path, keyword, expected} => "schema-catalog-container" {"actual"=>Record(actual), "path" => Text(path), "keyword" => Code(keyword), "expected" => Code(expected)},
        ReferenceType {actual,  path } => "schema-catalog-reference-type" { "actual"=>Record(actual), "path" => Text(path) },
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
    /// The package declares a different dialect.
    Dialect {
        /// Emitter name.
        surface: &'static str,
        /// Required value.
        expected: &'static str,
        /// Observed value.
        actual: String,
    },
    /// Package re-emission changes the declared identity.
    Identity {
        /// Emitter name.
        surface: &'static str,
        /// Required value.
        expected: String,
        /// Observed value.
        actual: String,
    },
    /// A re-emitted artifact differs in presence or content.
    Artifacts {
        /// Emitter name.
        surface: &'static str,
        /// Original location.
        path: String,
        /// Required value.
        expected: Option<Vec<u8>>,
        /// Observed value.
        actual: Option<Vec<u8>>,
    },
    /// A derived package field does not match its source.
    PackageField {
        /// Emitter name.
        surface: &'static str,
        /// Mismatched component.
        field: &'static str,
        /// First differing entry with both values and the original key.
        difference: Box<MapDifference>,
    },
    /// The retained source differs from its recorded fingerprint.
    Fingerprint {
        /// Required value.
        expected: u64,
        /// Observed value.
        actual: u64,
    },
    /// A schema names an unsupported JSON type.
    UnknownType {
        /// Original location.
        path: String,
        /// Original type name.
        name: String,
    },
    /// A schema repeats a JSON type name.
    RepeatedType {
        /// Original location.
        path: String,
        /// Original type name.
        name: String,
        /// Zero-based index.
        index: usize,
    },
    /// An enum repeats a value.
    RepeatedEnum {
        /// Original location.
        path: String,
        /// Zero-based index.
        index: usize,
        /// Original JSON value.
        value: Box<Value>,
    },
    /// An enum exceeds the value count limit.
    EnumLimit {
        /// Original location.
        path: String,
        /// Observed value.
        actual: usize,
        /// Inclusive limit.
        limit: usize,
    },
    /// A runtime value does not match its GraphQL representation.
    GraphqlValue {
        /// Original location.
        path: String,
        /// Codec direction.
        direction: &'static str,
        /// Required value.
        expected: &'static str,
        /// Original JSON value.
        value: Box<Value>,
    },
    /// A module occurs twice in the package topology.
    DuplicateModule {
        /// Original location.
        path: String,
    },
    /// Two module paths share a case-insensitive spelling.
    CollidingModules {
        /// First module path.
        previous: String,
        /// Original location.
        path: String,
    },
    /// A class route refers to an undeclared module.
    UndeclaredModule {
        /// Definition key.
        key: String,
        /// Original location.
        path: String,
    },
    /// A class has two routes.
    DuplicateRoute {
        /// Definition key.
        key: String,
    },
    /// No class belongs to the module.
    UnusedModule {
        /// Original location.
        path: String,
    },
    /// Class routes do not cover the definitions exactly.
    Routes {
        /// Definitions without routes.
        missing: Vec<String>,
        /// Routes without definitions.
        stale: Vec<String>,
    },
    /// A version exceeds the byte limit.
    VersionBytes {
        /// Original version string.
        version: String,
        /// Observed value.
        actual: usize,
        /// Inclusive limit.
        limit: usize,
    },
    /// A version contains non-ASCII syntax.
    VersionAscii {
        /// Original version string.
        version: String,
    },
    /// A version violates PEP 440.
    VersionSyntax {
        /// Original version string.
        version: String,
    },
    /// A Python path is empty or contains non-ASCII syntax.
    PathSyntax {
        /// Configuration field.
        role: &'static str,
        /// Original location.
        path: String,
    },
    /// A Python path exceeds the byte limit.
    PathBytes {
        /// Configuration field.
        role: &'static str,
        /// Original location.
        path: String,
        /// Observed value.
        actual: usize,
        /// Inclusive limit.
        limit: usize,
    },
    /// A Python path exceeds the component limit.
    PathComponents {
        /// Configuration field.
        role: &'static str,
        /// Original location.
        path: String,
        /// Observed value.
        actual: usize,
        /// Inclusive limit.
        limit: usize,
    },
    /// A component is invalid or reserved by Python.
    PathIdentifier {
        /// Configuration field.
        role: &'static str,
        /// Original location.
        path: String,
        /// Rejected component.
        component: String,
    },
    /// A component names a reserved device.
    PathDevice {
        /// Configuration field.
        role: &'static str,
        /// Original location.
        path: String,
        /// Rejected component.
        component: String,
    },
    /// The forward loss ledger no longer matches the emitted package.
    PackageLosses {
        /// Emitter name.
        surface: &'static str,
        /// First differing entry in canonical order.
        difference: purrdf_core::loss::LossDifference,
    },
    /// A module occupies the package initializer.
    Initializer {
        /// Original location.
        path: String,
    },
    /// A module shadows a generated root.
    GeneratedRoot {
        /// Original location.
        path: String,
        /// Rejected component.
        component: String,
    },
    /// A route exceeds its configuration allowance.
    ClassBytes {
        /// Definition key.
        key: String,
        /// Observed value.
        actual: usize,
        /// Inclusive limit.
        limit: usize,
    },
    /// The topology exceeds its configuration allowance.
    TopologyBytes {
        /// Observed value.
        actual: usize,
        /// Inclusive limit.
        limit: usize,
    },
    /// The metadata exceeds the node limit.
    MetadataNodes {
        /// Configuration field.
        role: &'static str,
        /// Observed value.
        actual: usize,
        /// Inclusive limit.
        limit: usize,
    },
    /// The configuration exceeds its byte limit.
    ConfigBytes {
        /// Observed value.
        actual: usize,
        /// Inclusive limit.
        limit: usize,
    },
    /// A generated path exceeds its byte limit.
    GeneratedPath {
        /// Package root.
        package: String,
        /// Original location.
        path: String,
        /// Observed value.
        actual: usize,
        /// Inclusive limit.
        limit: usize,
    },
    /// A docstring has no visible text.
    Docstring {
        /// Configuration field.
        role: &'static str,
        /// Original documentation.
        text: String,
    },
    /// A docstring exceeds its byte limit.
    DocstringBytes {
        /// Configuration field.
        role: &'static str,
        /// Original documentation.
        text: String,
        /// Observed value.
        actual: usize,
        /// Inclusive limit.
        limit: usize,
    },
    /// A module must also be a package.
    ModulePrefix {
        /// Original location.
        path: String,
        /// Conflicting prefix.
        prefix: String,
    },
    /// The package has too many relative paths.
    RelativeCount {
        /// Original location.
        path: String,
        /// Existing artifact count.
        current: usize,
        /// Inclusive limit.
        limit: usize,
    },
    /// A relative path exceeds its byte limit.
    RelativeBytes {
        /// Original location.
        path: String,
        /// Observed value.
        actual: usize,
        /// Inclusive limit.
        limit: usize,
    },
    /// Two artifacts share a case-insensitive spelling.
    ArtifactCollision {
        /// First module path.
        previous: String,
        /// Original location.
        path: String,
    },
    /// Class metadata exceeds the depth limit.
    ClassDepth {
        /// Definition key.
        key: String,
        /// Observed value.
        actual: usize,
        /// Inclusive limit.
        limit: usize,
    },
    /// Class metadata exceeds the node limit.
    ClassNodes {
        /// Definition key.
        key: String,
        /// Observed value.
        actual: usize,
        /// Inclusive limit.
        limit: usize,
    },
    /// Class metadata exceeds the byte limit.
    ClassMetadataBytes {
        /// Definition key.
        key: String,
        /// Observed value.
        actual: usize,
        /// Inclusive limit.
        limit: usize,
    },
    /// Configuration accounting overflows the platform counter.
    ConfigOverflow {
        /// Configuration field.
        role: &'static str,
        /// Original count.
        left: usize,
        /// Increment.
        right: usize,
    },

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
    /// A keyword has an invalid value.
    Keyword {
        /// Original location.
        path: String,
        /// Required value.
        expected: &'static str,
        /// Original JSON value.
        value: Box<Value>,
    },
    /// A keyword has an empty array.
    EmptyKeyword {
        /// Original location.
        path: String,
    },
    /// The type declaration has no alternatives.
    EmptyType {
        /// Original location.
        path: String,
    },
    /// A list of properties repeats a name.
    RepeatedProperty {
        /// Original location.
        path: String,
        /// Original property name.
        name: String,
        /// Zero-based index.
        index: usize,
    },
    /// A required property has no declaration.
    MissingProperty {
        /// Original location.
        path: String,
        /// Original property name.
        name: String,
        /// Zero-based index.
        index: usize,
    },
    /// The runtime cannot preserve a pattern.
    UnsupportedPattern {
        /// Original location.
        path: String,
        /// Original regular expression.
        pattern: String,
    },
    /// A reference does not name a definition directly.
    IndirectReference {
        /// Original location.
        path: String,
        /// Original reference.
        reference: String,
    },
    /// A closed object omits a required property schema.
    ClosedObjectProperty {
        /// Original location.
        path: String,
        /// Original property name.
        name: String,
    },
    /// Storage refused retention of a diagnostic field.
    Storage(purrdf_lex::allocation::StorageError),
}

impl SchemaEmissionError {
    pub(crate) fn keyword(
        path: &impl std::fmt::Display,
        expected: &'static str,
        value: &Value,
    ) -> Self {
        let mut resident = purrdf_lex::allocation::Resident;
        let mut memory = purrdf_lex::allocation::Memory::new(&mut resident);
        memory
            .format(path)
            .and_then(|path| {
                Self::retain_value(value).map(|value| Self::Keyword {
                    path,
                    expected,
                    value,
                })
            })
            .unwrap_or_else(Self::Storage)
    }
    pub(crate) fn indirect_reference(path: &impl std::fmt::Display, reference: &str) -> Self {
        let mut resident = purrdf_lex::allocation::Resident;
        let mut memory = purrdf_lex::allocation::Memory::new(&mut resident);
        memory
            .format(path)
            .and_then(|path| {
                memory
                    .string(reference)
                    .map(|reference| Self::IndirectReference { path, reference })
            })
            .unwrap_or_else(Self::Storage)
    }
    pub(crate) fn check_artifacts(
        surface: &'static str,
        expected: &std::collections::BTreeMap<String, Vec<u8>>,
        actual: &std::collections::BTreeMap<String, Vec<u8>>,
    ) -> Result<(), Self> {
        if expected == actual {
            return Ok(());
        }
        let path = expected
            .keys()
            .chain(actual.keys())
            .find(|key| expected.get(*key) != actual.get(*key))
            .expect("unequal artifact maps differ in at least one entry");
        let mut resident = purrdf_lex::allocation::Resident;
        let mut memory = purrdf_lex::allocation::Memory::new(&mut resident);
        Err(Self::Artifacts {
            surface,
            path: memory.string(path)?,
            expected: expected
                .get(path)
                .map(|bytes| memory.collect(bytes.iter().copied()))
                .transpose()?,
            actual: actual
                .get(path)
                .map(|bytes| memory.collect(bytes.iter().copied()))
                .transpose()?,
        })
    }

    pub(crate) fn check_losses(
        surface: &'static str,
        expected: &purrdf_core::LossLedger,
        actual: &purrdf_core::LossLedger,
    ) -> Result<(), Self> {
        if let Some(difference) = expected.first_difference(actual)? {
            return Err(Self::PackageLosses {
                surface,
                difference,
            });
        }
        Ok(())
    }

    pub(crate) fn retain_value(
        value: &Value,
    ) -> Result<Box<Value>, purrdf_lex::allocation::StorageError> {
        let mut resident = purrdf_lex::allocation::Resident;
        let mut memory = purrdf_lex::allocation::Memory::new(&mut resident);
        let value = value.clone_with_memory(&mut memory)?;
        memory.boxed(value)
    }
}

impl std::fmt::Display for SchemaEmissionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Dialect {
                surface,
                expected,
                actual,
            } => write!(
                f,
                "{surface} package dialect must be {expected:?}, got {actual:?}"
            ),
            Self::Identity { surface, .. } => write!(
                f,
                "{surface} package identity differs from deterministic re-emission"
            ),
            Self::Artifacts { surface, .. } => write!(
                f,
                "{surface} package artifacts differ from deterministic re-emission"
            ),
            Self::PackageField { surface, field, .. } => write!(
                f,
                "{surface} package {field} differs from deterministic re-emission"
            ),
            Self::Fingerprint { .. } => f.write_str(
                "Pydantic package retained source schema differs from its emission fingerprint",
            ),
            Self::UnknownType { path, name } => {
                write!(f, "{path} names unsupported JSON Schema type {name:?}")
            }
            Self::RepeatedType { path, name, .. } => write!(f, "{path}/type repeats type {name:?}"),
            Self::RepeatedEnum { path, index, .. } => {
                write!(f, "{path}/enum repeats value at index {index}")
            }
            Self::EnumLimit { path, limit, .. } => {
                write!(f, "{path}/enum exceeds the {limit}-value limit")
            }
            Self::GraphqlValue { path, expected, .. } => {
                write!(f, "GraphQL value at {path} must be {expected}")
            }
            Self::DuplicateModule { path } => write!(
                f,
                "Pydantic topology declares module {path:?} more than once"
            ),
            Self::CollidingModules { previous, path } => write!(
                f,
                "Pydantic modules {previous:?} and {path:?} collide on a case-insensitive filesystem"
            ),
            Self::UndeclaredModule { key, path } => write!(
                f,
                "Pydantic class route {key:?} names undeclared module {path:?}"
            ),
            Self::DuplicateRoute { key } => write!(
                f,
                "Pydantic topology routes $defs key {key:?} more than once"
            ),
            Self::UnusedModule { path } => write!(
                f,
                "Pydantic topology declares leaf module {path:?} with no routed class"
            ),
            Self::Routes { missing, stale } => write!(
                f,
                "Pydantic topology must cover $defs exactly; missing routes={missing:?}, stale routes={stale:?}"
            ),
            Self::VersionBytes { actual, limit, .. } => write!(
                f,
                "Pydantic package version uses {actual} bytes; limit is {limit}"
            ),
            Self::VersionAscii { .. } => {
                f.write_str("Pydantic package version must contain only ASCII PEP 440 syntax")
            }
            Self::VersionSyntax { version } => write!(
                f,
                "Pydantic package version {version:?} is not a PEP 440 version"
            ),
            Self::PathSyntax { role, path } => write!(
                f,
                "{role} {path:?} must be a non-empty dotted sequence of ASCII Python identifiers"
            ),
            Self::PathBytes {
                role,
                path,
                actual,
                limit,
            } => write!(f, "{role} {path:?} uses {actual} bytes; limit is {limit}"),
            Self::PathComponents {
                role,
                path,
                actual,
                limit,
            } => write!(
                f,
                "{role} {path:?} has {actual} components; limit is {limit}"
            ),
            Self::PathIdentifier {
                role,
                path,
                component,
            } => write!(
                f,
                "{role} {path:?} contains invalid or keyword component {component:?}"
            ),
            Self::PathDevice {
                role,
                path,
                component,
            } => write!(
                f,
                "{role} {path:?} contains Windows-reserved device component {component:?}"
            ),
            Self::PackageLosses { surface, .. } => write!(
                f,
                "{surface} package forward loss ledger differs from deterministic re-emission"
            ),
            Self::Initializer { path } => write!(
                f,
                "Pydantic module path {path:?} contains reserved package initializer component \"__init__\""
            ),
            Self::GeneratedRoot { path, component } => write!(
                f,
                "Pydantic module path {path:?} collides with generated root module {component:?}"
            ),
            Self::ClassBytes { key, actual, limit } => write!(
                f,
                "Pydantic class route {key:?} uses {actual} configuration bytes; limit is {limit}"
            ),
            Self::TopologyBytes { actual, limit } => write!(
                f,
                "Pydantic topology uses {actual} configuration bytes; limit is {limit}"
            ),
            Self::MetadataNodes {
                role,
                actual,
                limit,
            } => write!(
                f,
                "{role} contains {actual} metadata nodes; limit is {limit}"
            ),
            Self::ConfigBytes { actual, limit } => write!(
                f,
                "Pydantic configuration uses {actual} bytes; limit is {limit}"
            ),
            Self::GeneratedPath {
                package,
                path,
                actual,
                limit,
            } => write!(
                f,
                "Pydantic generated artifact path {package}/{path} uses {actual} bytes; limit is {limit}"
            ),
            Self::Docstring { role, .. } => {
                write!(f, "{role} must be caller-supplied non-whitespace text")
            }
            Self::DocstringBytes {
                role,
                actual,
                limit,
                ..
            } => write!(f, "{role} uses {actual} bytes; limit is {limit}"),
            Self::ModulePrefix { path, prefix } => write!(
                f,
                "Pydantic module path {path:?} requires {prefix:?} to be a package, but it is also declared as a module file"
            ),
            Self::RelativeCount { limit, .. } => {
                write!(f, "Pydantic package exceeds the {limit}-artifact limit")
            }
            Self::RelativeBytes {
                path,
                actual,
                limit,
            } => write!(
                f,
                "Pydantic relative artifact path {path:?} uses {actual} bytes; limit is {limit}"
            ),
            Self::ArtifactCollision { previous, path } => write!(
                f,
                "Pydantic artifact paths {previous:?} and {path:?} collide on a case-insensitive filesystem"
            ),
            Self::ClassDepth { key, limit, .. } => write!(
                f,
                "Pydantic class route {key:?} metadata exceeds depth limit {limit}"
            ),
            Self::ClassNodes { key, limit, .. } => write!(
                f,
                "Pydantic class route {key:?} metadata exceeds node limit {limit}"
            ),
            Self::ClassMetadataBytes { key, limit, .. } => write!(
                f,
                "Pydantic class route {key:?} metadata exceeds byte limit {limit}"
            ),
            Self::ConfigOverflow { role, .. } => {
                write!(f, "{role} exceeds the platform usize range")
            }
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
            Self::Keyword { path, expected, .. } => write!(f, "{path} must be {expected}"),
            Self::EmptyKeyword { path } => write!(f, "{path} cannot be empty"),
            Self::EmptyType { path } => write!(f, "{path} array cannot be empty"),
            Self::RepeatedProperty { path, name, .. } => {
                write!(f, "{path} repeats property {name:?}")
            }
            Self::MissingProperty { path, name, .. } => {
                write!(f, "{path} names {name:?}, which is absent from properties")
            }
            Self::UnsupportedPattern { path, pattern } => write!(
                f,
                "pattern at {path} has no proven equivalent semantics in Pydantic's Rust regex engine: {pattern:?}"
            ),
            Self::IndirectReference { path, .. } => {
                write!(f, "{path} is not a direct #/$defs reference")
            }
            Self::ClosedObjectProperty { path, name } => write!(
                f,
                "{path} names {name:?}, but the closed object has no matching property schema"
            ),
            Self::Storage(cause) => cause.fmt(f),
        }
    }
}
purrdf_lex::variant_from!(SchemaEmissionError { Storage(purrdf_lex::allocation::StorageError) });
purrdf_hash::error_sources!(SchemaEmissionError,patterns Self::Storage(cause)=>cause,);
impl purrdf_hash::error::StructuredError for SchemaEmissionError {
    purrdf_hash::error_visit! {
        Dialect { surface, expected, actual } => "schema-emitter-dialect" {
            "surface" => Code(surface),
            "expected" => Code(expected),
            "actual" => Text(actual),
        },
        Identity { surface, expected, actual } => "schema-emitter-identity" {
            "surface" => Code(surface),
            "expected" => Text(expected),
            "actual" => Text(actual),
        },
        Artifacts { surface, path, expected, actual } => "schema-emitter-artifacts" {
            "surface" => Code(surface),
            "path" => Text(path),
            "expected" => Value(expected.as_deref().map_or(purrdf_hash::error::ErrorValue::Absent,purrdf_hash::error::ErrorValue::Bytes)),
            "actual" => Value(actual.as_deref().map_or(purrdf_hash::error::ErrorValue::Absent,purrdf_hash::error::ErrorValue::Bytes)),
        },
        PackageField {surface,field,difference}=>"schema-emitter-package-field"{
            "surface"=>Code(surface),"field"=>Code(field),"difference"=>Record(difference.as_ref()),
        },
        Fingerprint { expected, actual } => "schema-emitter-fingerprint" {
            "expected" => Unsigned(u128::from(*expected)),
            "actual" => Unsigned(u128::from(*actual)),
        },
        UnknownType { path, name } => "schema-emitter-unknown-type" {
            "path" => Text(path),
            "name" => Text(name),
        },
        RepeatedType { path, name, index } => "schema-emitter-repeated-type" {
            "path" => Text(path),
            "name" => Text(name),
            "index" => Unsigned(*index as u128),
        },
        RepeatedEnum { path, index, value } => "schema-emitter-repeated-enum" {
            "path" => Text(path),
            "index" => Unsigned(*index as u128),
            "value" => Record(value.as_ref()),
        },
        EnumLimit { path, actual, limit } => "schema-emitter-enum-limit" {
            "path" => Text(path),
            "actual" => Unsigned(*actual as u128),
            "limit" => Unsigned(*limit as u128),
        },
        GraphqlValue { path, direction, expected, value } => "schema-emitter-graphql-value" {
            "path" => Text(path),
            "direction" => Code(direction),
            "expected" => Code(expected),
            "value" => Record(value.as_ref()),
        },
        DuplicateModule { path } => "schema-emitter-duplicate-module" {
            "path" => Text(path),
        },
        CollidingModules { previous, path } => "schema-emitter-colliding-modules" {
            "previous" => Text(previous),
            "path" => Text(path),
        },
        UndeclaredModule { key, path } => "schema-emitter-undeclared-module" {
            "key" => Text(key),
            "path" => Text(path),
        },
        DuplicateRoute { key } => "schema-emitter-duplicate-route" {
            "key" => Text(key),
        },
        UnusedModule { path } => "schema-emitter-unused-module" {
            "path" => Text(path),
        },
        Routes { missing, stale } => "schema-emitter-routes" {
            "missing" => List(missing.iter().map(|key| purrdf_hash::error::ErrorValue::Text(key))),
            "stale" => List(stale.iter().map(|key| purrdf_hash::error::ErrorValue::Text(key))),
        },
        VersionBytes { version, actual, limit } => "schema-emitter-version-bytes" {
            "version" => Text(version),
            "actual" => ByteCount(*actual as u128),
            "limit" => ByteCount(*limit as u128),
        },
        VersionAscii { version } => "schema-emitter-version-ascii" {
            "version" => Text(version),
        },
        VersionSyntax { version } => "schema-emitter-version-syntax" {
            "version" => Text(version),
        },
        PathSyntax { role, path } => "schema-emitter-path-syntax" {
            "role" => Code(role),
            "path" => Text(path),
        },
        PathBytes { role, path, actual, limit } => "schema-emitter-path-bytes" {
            "role" => Code(role),
            "path" => Text(path),
            "actual" => ByteCount(*actual as u128),
            "limit" => ByteCount(*limit as u128),
        },
        PathComponents { role, path, actual, limit } => "schema-emitter-path-components" {
            "role" => Code(role),
            "path" => Text(path),
            "actual" => Unsigned(*actual as u128),
            "limit" => Unsigned(*limit as u128),
        },
        PathIdentifier { role, path, component } => "schema-emitter-path-identifier" {
            "role" => Code(role),
            "path" => Text(path),
            "component" => Text(component),
        },
        PathDevice { role, path, component } => "schema-emitter-path-device" {
            "role" => Code(role),
            "path" => Text(path),
            "component" => Text(component),
        },
        PackageLosses {surface,difference}=>"schema-emitter-package-losses"{
            "surface"=>Code(surface),"difference"=>Record(difference),
        },
        Initializer { path } => "schema-emitter-initializer" {
            "path" => Text(path),
        },
        GeneratedRoot { path, component } => "schema-emitter-generated-root" {
            "path" => Text(path),
            "component" => Text(component),
        },
        ClassBytes { key, actual, limit } => "schema-emitter-class-bytes" {
            "key" => Text(key),
            "actual" => ByteCount(*actual as u128),
            "limit" => ByteCount(*limit as u128),
        },
        TopologyBytes { actual, limit } => "schema-emitter-topology-bytes" {
            "actual" => ByteCount(*actual as u128),
            "limit" => ByteCount(*limit as u128),
        },
        MetadataNodes { role, actual, limit } => "schema-emitter-metadata-nodes" {
            "role" => Code(role),
            "actual" => Unsigned(*actual as u128),
            "limit" => Unsigned(*limit as u128),
        },
        ConfigBytes { actual, limit } => "schema-emitter-config-bytes" {
            "actual" => ByteCount(*actual as u128),
            "limit" => ByteCount(*limit as u128),
        },
        GeneratedPath { package, path, actual, limit } => "schema-emitter-generated-path" {
            "package" => Text(package),
            "path" => Text(path),
            "actual" => ByteCount(*actual as u128),
            "limit" => ByteCount(*limit as u128),
        },
        Docstring { role, text } => "schema-emitter-docstring" {
            "role" => Code(role),
            "text" => Text(text),
        },
        DocstringBytes { role, text, actual, limit } => "schema-emitter-docstring-bytes" {
            "role" => Code(role),
            "text" => Text(text),
            "actual" => ByteCount(*actual as u128),
            "limit" => ByteCount(*limit as u128),
        },
        ModulePrefix { path, prefix } => "schema-emitter-module-prefix" {
            "path" => Text(path),
            "prefix" => Text(prefix),
        },
        RelativeCount { path, current, limit } => "schema-emitter-relative-count" {
            "path" => Text(path),
            "current" => Unsigned(*current as u128),
            "limit" => Unsigned(*limit as u128),
        },
        RelativeBytes { path, actual, limit } => "schema-emitter-relative-bytes" {
            "path" => Text(path),
            "actual" => ByteCount(*actual as u128),
            "limit" => ByteCount(*limit as u128),
        },
        ArtifactCollision { previous, path } => "schema-emitter-artifact-collision" {
            "previous" => Text(previous),
            "path" => Text(path),
        },
        ClassDepth { key, actual, limit } => "schema-emitter-class-depth" {
            "key" => Text(key),
            "actual" => Unsigned(*actual as u128),
            "limit" => Unsigned(*limit as u128),
        },
        ClassNodes { key, actual, limit } => "schema-emitter-class-nodes" {
            "key" => Text(key),
            "actual" => Unsigned(*actual as u128),
            "limit" => Unsigned(*limit as u128),
        },
        ClassMetadataBytes { key, actual, limit } => "schema-emitter-class-metadata-bytes" {
            "key" => Text(key),
            "actual" => ByteCount(*actual as u128),
            "limit" => ByteCount(*limit as u128),
        },
        ConfigOverflow { role, left, right } => "schema-emitter-config-overflow" {
            "role" => Code(role),
            "left" => Unsigned(*left as u128),
            "right" => Unsigned(*right as u128),
        },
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
        Keyword { path, expected, value } => "schema-emitter-keyword" {
            "path" => Text(path),
            "expected" => Code(expected),
            "value" => Record(value.as_ref()),
        },
        EmptyKeyword { path } => "schema-emitter-empty-keyword" {
            "path" => Text(path),
        },
        EmptyType { path } => "schema-emitter-empty-type" {
            "path" => Text(path),
        },
        RepeatedProperty { path, name, index } => "schema-emitter-repeated-property" {
            "path" => Text(path),
            "name" => Text(name),
            "index" => Unsigned(*index as u128),
        },
        MissingProperty { path, name, index } => "schema-emitter-missing-property" {
            "path" => Text(path),
            "name" => Text(name),
            "index" => Unsigned(*index as u128),
        },
        UnsupportedPattern { path, pattern } => "schema-emitter-unsupported-pattern" {
            "path" => Text(path),
            "pattern" => Text(pattern),
        },
        IndirectReference { path, reference } => "schema-emitter-indirect-reference" {
            "path" => Text(path),
            "reference" => Text(reference),
        },
        ClosedObjectProperty { path, name } => "schema-emitter-closed-object-property" {
            "path" => Text(path),
            "name" => Text(name),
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
        let mut root = crate::json_model::into_object(document).map_err(|value| {
            SchemaCatalogError::RootType {
                actual: value.kind(),
            }
        })?;
        let definitions = root
            .remove("$defs")
            .ok_or(SchemaCatalogError::DefinitionsType { actual: None })?;
        let definitions = crate::json_model::into_object(definitions).map_err(|value| {
            SchemaCatalogError::DefinitionsType {
                actual: Some(value.kind()),
            }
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
                actual: value.kind(),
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
                actual: reference.kind(),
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
                    actual: children.kind(),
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
                    actual: children.kind(),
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
    fn emitter_refusals_preserve_the_schema_location_and_runtime_value() {
        use purrdf_hash::error::ErrorValue;
        use purrdf_testkit::error_capture::Capture;
        let graph =
            crate::GraphqlConfig::new("Example", "Package", "Module", "JsonCarrier").unwrap();
        let typescript = crate::TypeScriptConfig::new("example", "Package", "Module").unwrap();
        let pydantic = crate::PydanticConfig::new("example", "Package", "Module").unwrap();
        let schema = compiled(&json!({"$defs":{"X":{"type":"bogus"}}}));
        let catalog = CompiledSchemaCatalog::parse(&schema).unwrap();
        let graphql_error = catalog.emit_graphql(&graph).unwrap_err();
        let typescript_error = catalog.emit_typescript(&typescript).unwrap_err();
        let pydantic_error = catalog.emit_pydantic(&pydantic).unwrap_err();
        let refusals: [&dyn purrdf_hash::error::StructuredError; 3] =
            [&graphql_error, &typescript_error, &pydantic_error];
        for refusal in refusals {
            let cause = Capture::read(refusal).child("cause");
            assert_eq!(cause.code, "schema-emitter-unknown-type");
            assert!(matches!(
                cause.field("path"),
                ErrorValue::Text("#/$defs/X/type")
            ));
            assert!(matches!(cause.field("name"), ErrorValue::Text("bogus")));
        }
        let schema = compiled(&json!({"$defs":{"X":{"type":"string"}}}));
        let catalog = CompiledSchemaCatalog::parse(&schema).unwrap();
        let package = catalog.emit_graphql(&graph).unwrap();
        let value = json!("text");
        assert_eq!(package.encode_input("X", &value).unwrap(), value);
        let error = package.encode_input("X", &Value::Bool(true)).unwrap_err();
        let cause = Capture::read(&error).child("cause");
        assert!(matches!(cause.field("path"), ErrorValue::Text("#/$defs/X")));
        assert!(matches!(
            cause.field("direction"),
            ErrorValue::Code("encode-input")
        ));
        assert!(matches!(
            cause.child("value").field("value"),
            ErrorValue::Boolean(true)
        ));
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
            let fields = purrdf_testkit::error_capture::Capture::read(&error);
            match schema_json {
                "{}" => assert!(matches!(
                    fields.field("actual"),
                    purrdf_hash::error::ErrorValue::Absent
                )),
                r#"{"$defs":[]}"# => assert_eq!(fields.child("actual").code, "json-kind-array"),
                _ => {}
            }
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
