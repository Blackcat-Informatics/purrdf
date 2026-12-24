// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Deterministic [`CompiledSchema`] → Pydantic v2 package emitter.
//!
//! The emitter is deliberately repository- and filesystem-free: it consumes the
//! JSON Schema already compiled by [`crate::json_schema`] and returns an in-memory
//! package artifact map. Package identity and human-facing module documentation
//! are caller configuration; PurRDF neither mints vocabulary nor fabricates a
//! downstream brand.
//!
//! With only [`PydanticConfig::new`], emission retains the byte-stable flat
//! `models.py` layout. A caller may instead attach a total
//! [`PydanticPackageTopology`] that routes every `$defs` entry to one portable
//! dotted leaf module, supplies its class documentation and sorted JSON metadata,
//! and optionally attach a [`PydanticVersionStamp`]. Routed packages share one
//! schema table and runtime base, emit intermediate initializers, and resolve the
//! complete cross-module reference graph through explicit symbol tables. Missing,
//! stale, unused, colliding, or over-limit configuration fails before a package is
//! returned; PurRDF never infers ownership or assigns semantics to metadata keys.
//!
//! Generated models use strict Pydantic scalar carriers, aliases matching the
//! JSON property names, and a class-owned schema hook taken from the same `$defs`
//! input. Consequently `model_json_schema(by_alias=True)`
//! reconstructs the originating definition (modulo the returned reversible
//! `$defs`-key → Python-class map). JSON Schema assertions that have no exact
//! Pydantic runtime-annotation equivalent remain on that schema surface and are
//! also recorded, at their JSON-pointer location, on [`PydanticPackage::losses`].
//! Patterns outside the proven common grammar instead return a typed error
//! before a package is produced, including patterns nested in other assertions.
//!
//! Arbitrary Python source has no unique JSON Schema acceptance relation, so it
//! is not treated as an inverse format. A [`PydanticPackage`] emitted by PurRDF
//! retains and verifies its exact source schema, artifact set, and reversible
//! model map; [`import_pydantic_package`] is the deterministic reverse surface.
//! Pydantic's live `model_json_schema()` remains an independent oracle for the
//! generated runtime models.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use crate::json_model::{Map, Object, Value, ValueKind};
// A JSON string literal is a valid Python `str` literal with the same value.
use crate::json_model::{json_string as python_string, push_json_string as push_python_string};
use ::purrdf_rdf::loss::{LossEntry, LossLedger};
use purrdf_hash::fnv::fnv1a64;

use crate::json_schema::CompiledSchema;
use crate::schema_catalog::{
    CompiledSchemaCatalog, EmissionInput, SchemaPath, definition_path, finish_text, reference_key,
    schema_array_keywords, schema_map_keywords, schema_single_keywords,
};
use crate::schema_import::{ImportedShapes, SchemaImportConfig, import_json_schema_from};

mod config;
mod linker;

pub use self::config::{
    PydanticClassConfig, PydanticModuleConfig, PydanticPackageTopology, PydanticVersionStamp,
};
use self::linker::{LinkedHelper, LinkedModule, RoutedPackagePlan, relative_root_import};

const MODELS_MODULE: &str = "models";
const BASE_MODULE: &str = "_base";
const BASE_CLASS: &str = "PurrdfBaseModel";

/// The Python source of the runtime `uniqueItems` check: JSON Schema's
/// equality (numbers by value, `true` never `1`, objects by members) over the
/// raw JSON input, run before any item is coerced — a coerced item (a parsed
/// `datetime`, say) could make two distinct JSON strings equal.
const UNIQUE_ITEMS_HELPER: &str = "def _purrdf_json_key(value: Any) -> Any:
    if isinstance(value, bool):
        return (\"boolean\", value)
    if isinstance(value, (int, float)):
        if isinstance(value, float) and not math.isfinite(value):
            return (\"number\", repr(value))
        return (\"number\", Fraction(value))
    if isinstance(value, str):
        return (\"string\", value)
    if value is None:
        return (\"null\",)
    if isinstance(value, (list, tuple)):
        return (\"array\", tuple(_purrdf_json_key(item) for item in value))
    if isinstance(value, dict):
        return (
            \"object\",
            tuple(sorted((str(key), _purrdf_json_key(item)) for key, item in value.items())),
        )
    return (\"other\", repr(value))


def _purrdf_unique_items(value: Any) -> Any:
    if isinstance(value, list):
        seen: set[Any] = set()
        for item in value:
            key = _purrdf_json_key(item)
            if key in seen:
                raise ValueError(\"array items must be unique (JSON Schema uniqueItems)\")
            seen.add(key)
    return value


";

/// The Python source of the runtime JSON Schema `not`: the negated schema is
/// evaluated over the raw JSON input by [`NegationSupport`]'s closed keyword
/// table, with JSON Schema's semantics — numbers by exact value (`true` is no
/// number), string lengths in code points, `pattern` through Pydantic's own
/// regex engine (the one `Field(pattern=...)` uses) with search semantics, and
/// `$ref` into the package's `$defs` table.
const NEGATION_HELPER: &str = "_PURRDF_PATTERNS: dict[str, Any] = {}


def _purrdf_pattern_matches(pattern: str, value: str) -> bool:
    adapter = _PURRDF_PATTERNS.get(pattern)
    if adapter is None:
        adapter = TypeAdapter(Annotated[str, Field(pattern=pattern)])
        _PURRDF_PATTERNS[pattern] = adapter
    try:
        adapter.validate_python(value)
    except ValidationError:
        return False
    return True


def _purrdf_is_number(value: Any) -> bool:
    return isinstance(value, (int, float)) and not isinstance(value, bool)


def _purrdf_has_type(kind: str, value: Any) -> bool:
    if kind == \"null\":
        return value is None
    if kind == \"boolean\":
        return isinstance(value, bool)
    if kind == \"number\":
        return _purrdf_is_number(value)
    if kind == \"integer\":
        return _purrdf_is_number(value) and Fraction(value).denominator == 1
    if kind == \"string\":
        return isinstance(value, str)
    if kind == \"array\":
        return isinstance(value, list)
    if kind == \"object\":
        return isinstance(value, dict)
    return False


def _purrdf_matches(schema: Any, value: Any, defs: Any) -> bool:
    if schema is True:
        return True
    if schema is False:
        return False
    for keyword, argument in schema.items():
        if keyword == \"$ref\":
            if not _purrdf_matches(defs[argument.rsplit(\"/\", 1)[1]], value, defs):
                return False
        elif keyword == \"type\":
            kinds = argument if isinstance(argument, list) else [argument]
            if not any(_purrdf_has_type(kind, value) for kind in kinds):
                return False
        elif keyword == \"const\":
            if _purrdf_json_key(value) != _purrdf_json_key(argument):
                return False
        elif keyword == \"enum\":
            if all(_purrdf_json_key(value) != _purrdf_json_key(item) for item in argument):
                return False
        elif keyword == \"not\":
            if _purrdf_matches(argument, value, defs):
                return False
        elif keyword == \"allOf\":
            if not all(_purrdf_matches(branch, value, defs) for branch in argument):
                return False
        elif keyword == \"anyOf\":
            if not any(_purrdf_matches(branch, value, defs) for branch in argument):
                return False
        elif keyword == \"oneOf\":
            if sum(1 for branch in argument if _purrdf_matches(branch, value, defs)) != 1:
                return False
        elif keyword == \"if\":
            branch = schema.get(\"then\", True) if _purrdf_matches(argument, value, defs) else schema.get(\"else\", True)
            if not _purrdf_matches(branch, value, defs):
                return False
        elif keyword in (\"then\", \"else\"):
            continue
        elif isinstance(value, dict):
            if keyword == \"properties\":
                for name, child in argument.items():
                    if name in value and not _purrdf_matches(child, value[name], defs):
                        return False
            elif keyword == \"required\":
                if any(name not in value for name in argument):
                    return False
            elif keyword == \"additionalProperties\":
                named = schema.get(\"properties\", {})
                for name, child in value.items():
                    if name not in named and not _purrdf_matches(argument, child, defs):
                        return False
            elif keyword == \"minProperties\":
                if len(value) < argument:
                    return False
            elif keyword == \"maxProperties\":
                if len(value) > argument:
                    return False
        elif isinstance(value, list):
            if keyword == \"items\":
                start = len(schema.get(\"prefixItems\", []))
                if not all(_purrdf_matches(argument, item, defs) for item in value[start:]):
                    return False
            elif keyword == \"prefixItems\":
                if not all(_purrdf_matches(child, item, defs) for child, item in zip(argument, value)):
                    return False
            elif keyword == \"minItems\":
                if len(value) < argument:
                    return False
            elif keyword == \"maxItems\":
                if len(value) > argument:
                    return False
            elif keyword == \"uniqueItems\":
                if argument and len({_purrdf_json_key(item) for item in value}) != len(value):
                    return False
            elif keyword == \"contains\":
                count = sum(1 for item in value if _purrdf_matches(argument, item, defs))
                if count < schema.get(\"minContains\", 1) or count > schema.get(\"maxContains\", count):
                    return False
        elif isinstance(value, str):
            if keyword == \"pattern\":
                if not _purrdf_pattern_matches(argument, value):
                    return False
            elif keyword == \"minLength\":
                if len(value) < argument:
                    return False
            elif keyword == \"maxLength\":
                if len(value) > argument:
                    return False
        elif _purrdf_is_number(value):
            number = Fraction(value)
            if keyword == \"minimum\" and number < Fraction(argument):
                return False
            if keyword == \"maximum\" and number > Fraction(argument):
                return False
            if keyword == \"exclusiveMinimum\" and number <= Fraction(argument):
                return False
            if keyword == \"exclusiveMaximum\" and number >= Fraction(argument):
                return False
            if keyword == \"multipleOf\" and (number / Fraction(argument)).denominator != 1:
                return False
    return True


def _purrdf_rejects(schema: Any, defs: Any) -> Callable[[Any], Any]:
    def reject(value: Any) -> Any:
        if _purrdf_matches(schema, value, defs):
            raise ValueError(\"the value matches a schema it must not (JSON Schema not)\")
        return value

    return reject


def _purrdf_requires(schema: Any, defs: Any) -> Callable[[Any], Any]:
    def require(value: Any) -> Any:
        if not _purrdf_matches(schema, value, defs):
            raise ValueError(
                \"the value does not match a schema it must (JSON Schema allOf, oneOf or contains)\"
            )
        return value

    return require


";

/// Fixed generated-package dialect and reverse-loss source identifier.
pub const PYDANTIC_DIALECT: &str = "pydantic-v2";

/// Caller-owned configuration for a generated Pydantic package.
///
/// There is intentionally no [`Default`] implementation: package identity and
/// prose must come from the caller, never from a vocabulary baked into PurRDF.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PydanticConfig {
    package_name: String,
    package_docstring: String,
    models_docstring: String,
    topology: Option<PydanticPackageTopology>,
    version_stamp: Option<PydanticVersionStamp>,
}

impl PydanticConfig {
    /// Validate and construct an emitter configuration.
    ///
    /// `package_name` may be a dotted Python package path. Every component must
    /// be a portable, non-keyword ASCII Python identifier. Both docstrings must
    /// contain non-whitespace caller text and all values must satisfy the fixed
    /// generated-package resource ceilings.
    ///
    /// # Errors
    ///
    /// Returns [`PydanticError`] for an invalid package path or blank docstring.
    pub fn new(
        package_name: impl Into<String>,
        package_docstring: impl Into<String>,
        models_docstring: impl Into<String>,
    ) -> Result<Self, PydanticError> {
        let package_name = package_name.into();
        let package_docstring = package_docstring.into();
        let models_docstring = models_docstring.into();

        config::validate_base_config(&package_name, &package_docstring, &models_docstring)?;

        Ok(Self {
            package_name,
            package_docstring,
            models_docstring,
            topology: None,
            version_stamp: None,
        })
    }

    /// Attach a validated, total caller-owned package topology.
    ///
    /// Exact coverage of the emitted schema's `$defs` is checked by
    /// [`emit_pydantic`]. This builder validates package-relative artifact paths
    /// and aggregate configuration resources immediately.
    ///
    /// # Errors
    ///
    /// Returns [`PydanticError`] when the combined package configuration exceeds
    /// a fixed resource or portable-path ceiling.
    pub fn with_topology(
        mut self,
        topology: PydanticPackageTopology,
    ) -> Result<Self, PydanticError> {
        config::validate_full_config(
            &self.package_name,
            &self.package_docstring,
            &self.models_docstring,
            Some(&topology),
            self.version_stamp.as_ref(),
        )?;
        self.topology = Some(topology);
        Ok(self)
    }

    /// Attach a caller-owned PEP 440 version source.
    ///
    /// # Errors
    ///
    /// Returns [`PydanticError`] when the combined package configuration exceeds
    /// a fixed resource or portable-path ceiling.
    pub fn with_version_stamp(
        mut self,
        version_stamp: PydanticVersionStamp,
    ) -> Result<Self, PydanticError> {
        config::validate_full_config(
            &self.package_name,
            &self.package_docstring,
            &self.models_docstring,
            self.topology.as_ref(),
            Some(&version_stamp),
        )?;
        self.version_stamp = Some(version_stamp);
        Ok(self)
    }

    /// The dotted Python package name.
    #[must_use]
    pub fn package_name(&self) -> &str {
        &self.package_name
    }

    /// Caller-supplied package docstring.
    #[must_use]
    pub fn package_docstring(&self) -> &str {
        &self.package_docstring
    }

    /// Caller-supplied models-module docstring.
    #[must_use]
    pub fn models_docstring(&self) -> &str {
        &self.models_docstring
    }

    /// Caller-owned routed package topology, when configured.
    #[must_use]
    pub const fn topology(&self) -> Option<&PydanticPackageTopology> {
        self.topology.as_ref()
    }

    /// Caller-owned package version source, when configured.
    #[must_use]
    pub const fn version_stamp(&self) -> Option<&PydanticVersionStamp> {
        self.version_stamp.as_ref()
    }
}

/// Deterministic generated Pydantic package and its runtime-projection losses.
///
/// Artifact paths are always package-relative and sorted. [`Self::model_paths`]
/// is the authoritative source-definition-to-import map for both flat and routed
/// layouts; consumers do not need to reproduce name or topology normalization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PydanticPackage {
    /// Fixed generated-package dialect.
    pub dialect: String,
    /// Relative package paths → exact file bytes, sorted by path.
    pub artifacts: BTreeMap<String, Vec<u8>>,
    /// Source `$defs` key → importable generated model path, sorted by key.
    pub model_paths: BTreeMap<String, String>,
    /// JSON Schema assertions preserved on `model_json_schema()` but not exactly
    /// enforced by Pydantic runtime annotations.
    pub losses: LossLedger,
    source_schema_json: std::sync::Arc<str>,
    source_schema_fingerprint: u64,
    config: PydanticConfig,
}

impl PydanticPackage {
    /// Exact immutable source JSON Schema bytes retained for verified reverse
    /// import.
    #[must_use]
    pub fn source_schema_json(&self) -> &str {
        &self.source_schema_json
    }
}

crate::schema_catalog::catalog_emitter_error! {
    /// A malformed emitter configuration or input schema.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct PydanticError;
}

struct ArtifactAccumulator {
    artifacts: BTreeMap<String, Vec<u8>>,
    total_bytes: usize,
    limits: ArtifactLimits,
}

#[derive(Clone, Copy)]
struct ArtifactLimits {
    artifact_bytes: usize,
    output_bytes: usize,
    artifacts: usize,
}

impl ArtifactAccumulator {
    /// An accumulator for a package emitted from an `input_bytes`-byte
    /// compiled schema: each artifact and the whole package are bounded by
    /// the fixed ceilings or by [`crate::limits::emitted_bytes_bound`] of the
    /// input, whichever is larger.
    fn new(input_bytes: usize) -> Self {
        let derived = crate::limits::emitted_bytes_bound(input_bytes);
        Self::with_limits(ArtifactLimits {
            artifact_bytes: config::MAX_ARTIFACT_BYTES.max(derived),
            output_bytes: config::MAX_OUTPUT_BYTES.max(derived),
            artifacts: config::MAX_OUTPUT_ARTIFACTS,
        })
    }

    fn with_limits(limits: ArtifactLimits) -> Self {
        Self {
            artifacts: BTreeMap::new(),
            total_bytes: 0,
            limits,
        }
    }

    fn insert(&mut self, path: String, bytes: Vec<u8>) -> Result<(), PydanticError> {
        use crate::SchemaEmissionError;
        let attempted = bytes.len();
        if attempted > self.limits.artifact_bytes {
            return Err(SchemaEmissionError::ArtifactBytes {
                path,
                attempted,
                limit: self.limits.artifact_bytes,
            }
            .into());
        }
        let current = self.total_bytes;
        let Some(total_bytes) = current.checked_add(attempted) else {
            return Err(SchemaEmissionError::ByteOverflow {
                path,
                current,
                attempted,
            }
            .into());
        };
        if total_bytes > self.limits.output_bytes {
            return Err(SchemaEmissionError::OutputBytes {
                path,
                current,
                attempted,
                total: total_bytes,
                limit: self.limits.output_bytes,
            }
            .into());
        }
        if self.artifacts.len() == self.limits.artifacts {
            return Err(SchemaEmissionError::ArtifactCount {
                path,
                current: self.artifacts.len(),
                limit: self.limits.artifacts,
            }
            .into());
        }
        if self.artifacts.contains_key(&path) {
            return Err(SchemaEmissionError::Duplicate { path }.into());
        }
        self.artifacts.insert(path, bytes);
        self.total_bytes = total_bytes;
        Ok(())
    }

    fn finish(self) -> BTreeMap<String, Vec<u8>> {
        self.artifacts
    }

    fn relative_paths(&self, package_path: &str) -> Result<BTreeSet<String>, PydanticError> {
        let prefix = format!("{package_path}/");
        self.artifacts
            .keys()
            .map(|path| {
                if let Some(relative) = path.strip_prefix(&prefix) {
                    Ok(relative.to_owned())
                } else {
                    let mut resident = purrdf_lex::allocation::Resident;
                    let mut memory = purrdf_lex::allocation::Memory::new(&mut resident);
                    Err(crate::SchemaEmissionError::Outside {
                        path: memory.string(path)?,
                        package: memory.string(package_path)?,
                    }
                    .into())
                }
            })
            .collect()
    }
}

/// Emit a deterministic, filesystem-free Pydantic v2 package from one compiled
/// SHACL-derived JSON Schema.
///
/// Source-stage losses remain on [`CompiledSchema::losses`]. The returned ledger
/// is specifically the next projection step, `json-schema` → `pydantic-v2`.
///
/// # Errors
///
/// Returns [`PydanticError`] when `schema_json` is malformed, `$defs` is absent
/// or malformed, a reference is external/dangling, required/property declarations
/// disagree, a pattern has no proven equivalent runtime semantics, two source
/// names collide after Python identifier normalization, a routed topology is not an exact total partition, or a fixed input/configuration/
/// output resource ceiling is exceeded. The function returns no partial package.
pub fn emit_pydantic(
    compiled: &CompiledSchema,
    config: &PydanticConfig,
) -> Result<PydanticPackage, PydanticError> {
    EmissionInput::standalone(compiled)?.emit_pydantic(config)
}

impl CompiledSchemaCatalog {
    /// Emit a Pydantic package from the validated snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`PydanticError`] for the same language and resource
    /// constraints as [`crate::emit_pydantic`].
    pub fn emit_pydantic(&self, config: &PydanticConfig) -> Result<PydanticPackage, PydanticError> {
        EmissionInput::Shared(self).emit_pydantic(config)
    }
}

impl EmissionInput<'_> {
    fn emit_pydantic(self, config: &PydanticConfig) -> Result<PydanticPackage, PydanticError> {
        let defs = self.definitions();

        let routed = config.topology().is_some();
        let names = definition_names(defs, routed)?;

        let mut renderer = Renderer::new(&names, defs, routed);
        for (key, definition) in defs {
            renderer.audit_schema(definition, &definition_path(key))?;
        }

        // The module catalog and the class body carry the same literal.
        // Rewrite each definition once, keeping class-name order in the module.
        let mut literals = BTreeMap::new();
        for (key, definition) in defs {
            let rewritten = rewrite_references(definition, &names)?;
            let name = names
                .get(key)
                .expect("definition_names covers every $defs key");
            literals.insert(name.as_str(), python_value(&rewritten));
        }
        let mut defs_literal = String::from("{");
        for (index, (name, literal)) in literals.iter().enumerate() {
            if index != 0 {
                defs_literal.push_str(", ");
            }
            push_python_string(&mut defs_literal, name);
            defs_literal.push_str(": ");
            defs_literal.push_str(literal);
        }
        defs_literal.push('}');

        let package_path = config.package_name.replace('.', "/");
        let mut artifacts = ArtifactAccumulator::new(self.source().len());
        let model_paths = if let Some(topology) = config.topology() {
            let mut plan = RoutedPackagePlan::compile(
                defs,
                &names,
                topology,
                config.package_name(),
                config.version_stamp().is_some(),
            )?;
            for (key, definition) in defs {
                let class_name = names
                    .get(key)
                    .expect("definition_names covers every $defs key");
                let class_config = topology
                    .classes()
                    .get(key)
                    .expect("the linker validated exact topology coverage");
                let helper_start = renderer.helpers.len();
                let source = renderer.render_definition(
                    key,
                    class_name,
                    definition,
                    &literals
                        .remove(class_name.as_str())
                        .expect("one literal per unique class"),
                    Some(class_config),
                )?;
                let helpers = renderer.helpers[helper_start..]
                    .iter()
                    .map(|(name, source)| LinkedHelper {
                        name: name.clone(),
                        source: source.clone(),
                    })
                    .collect();
                let mut private_symbols = BTreeSet::new();
                let is_record = definition.as_object().is_some_and(is_record_definition);
                if !is_record
                    && definition
                        .get("enum")
                        .and_then(Value::as_array)
                        .is_some_and(|values| values.iter().all(Value::is_string))
                {
                    private_symbols.insert(format!("_{class_name}Value"));
                }
                if !is_record {
                    private_symbols.insert(format!("_{class_name}Root"));
                }
                plan.attach_definition(key, source, helpers, private_symbols)?;
            }
            plan.validate_complete()?;

            artifacts.insert(
                format!("{package_path}/{BASE_MODULE}.py"),
                render_routed_base(config.models_docstring()).into_bytes(),
            )?;
            artifacts.insert(
                format!("{package_path}/_schema.py"),
                render_schema_module(config.models_docstring(), &defs_literal).into_bytes(),
            )?;
            for path in &plan.intermediate_packages {
                artifacts.insert(format!("{package_path}/{path}"), Vec::new())?;
            }
            for module in plan.modules.values() {
                artifacts.insert(
                    format!("{package_path}/{}", module.artifact_path),
                    render_routed_module(module).into_bytes(),
                )?;
            }
            artifacts.insert(
                format!("{package_path}/__init__.py"),
                render_routed_init(
                    config.package_docstring(),
                    &plan,
                    config.version_stamp().is_some(),
                )
                .into_bytes(),
            )?;
            if let Some(version) = config.version_stamp() {
                artifacts.insert(
                    format!("{package_path}/__about__.py"),
                    render_about(version).into_bytes(),
                )?;
            }
            artifacts.insert(format!("{package_path}/py.typed"), Vec::new())?;

            let emitted_paths = artifacts.relative_paths(&package_path)?;
            if emitted_paths != plan.artifact_paths {
                return Err(PydanticError::new(format!(
                    "Pydantic routed artifact plan drifted: planned={:?}, emitted={emitted_paths:?}",
                    plan.artifact_paths
                )));
            }
            plan.model_paths
        } else {
            let mut definitions = Vec::with_capacity(defs.len());
            let mut exports = Vec::with_capacity(defs.len());
            let mut model_paths = BTreeMap::new();
            for (key, definition) in defs {
                let class_name = names
                    .get(key)
                    .expect("definition_names covers every $defs key");
                definitions.push(
                    renderer.render_definition(
                        key,
                        class_name,
                        definition,
                        &literals
                            .remove(class_name.as_str())
                            .expect("one literal per unique class"),
                        None,
                    )?,
                );
                exports.push(class_name.clone());
                model_paths.insert(
                    key.clone(),
                    format!("{}.{}.{}", config.package_name, MODELS_MODULE, class_name),
                );
            }
            artifacts.insert(
                format!("{package_path}/{BASE_MODULE}.py"),
                render_base(config.models_docstring()).into_bytes(),
            )?;
            artifacts.insert(
                format!("{package_path}/{MODELS_MODULE}.py"),
                renderer
                    .finish_models(
                        config.models_docstring(),
                        &defs_literal,
                        &definitions,
                        &exports,
                    )
                    .into_bytes(),
            )?;
            artifacts.insert(
                format!("{package_path}/__init__.py"),
                if config.version_stamp().is_some() {
                    render_versioned_init(config.package_docstring(), &exports).into_bytes()
                } else {
                    render_init(config.package_docstring(), &exports).into_bytes()
                },
            )?;
            if let Some(version) = config.version_stamp() {
                artifacts.insert(
                    format!("{package_path}/__about__.py"),
                    render_about(version).into_bytes(),
                )?;
            }
            artifacts.insert(format!("{package_path}/py.typed"), Vec::new())?;
            model_paths
        };

        renderer.finish_losses();
        Ok(PydanticPackage {
            dialect: PYDANTIC_DIALECT.to_owned(),
            artifacts: artifacts.finish(),
            model_paths,
            losses: renderer.ledger,
            source_schema_json: self.retained_source(),
            source_schema_fingerprint: fnv1a64(self.source().as_bytes()),
            config: config.clone(),
        })
    }
}

/// Import a deterministic PurRDF-emitted Pydantic v2 package as SHACL shapes.
///
/// Arbitrary Python source is intentionally outside this API: Python classes
/// and validators do not define one reversible JSON Schema acceptance
/// relation. This function verifies the fixed package dialect, exact retained
/// source schema, complete artifact bytes, model map, and forward loss ledger
/// before using the shared schema importer.
///
/// # Errors
///
/// Returns [`PydanticError`] when any package field has drifted from a fresh
/// deterministic emission or when the retained source schema cannot be
/// imported with the caller's [`SchemaImportConfig`].
pub fn import_pydantic_package(
    package: &PydanticPackage,
    config: &SchemaImportConfig,
) -> Result<ImportedShapes, PydanticError> {
    if package.dialect != PYDANTIC_DIALECT {
        return Err(crate::SchemaEmissionError::Dialect {
            surface: "Pydantic",
            expected: PYDANTIC_DIALECT,
            actual: purrdf_lex::allocation::Memory::new(&mut purrdf_lex::allocation::Resident)
                .string(&package.dialect)?,
        }
        .into());
    }
    let actual = fnv1a64(package.source_schema_json.as_bytes());
    if actual != package.source_schema_fingerprint {
        return Err(crate::SchemaEmissionError::Fingerprint {
            expected: package.source_schema_fingerprint,
            actual,
        }
        .into());
    }
    {
        let expected = CompiledSchemaCatalog::reparse(&package.source_schema_json)?
            .emit_pydantic(&package.config)?;
        crate::SchemaEmissionError::check_artifacts(
            "Pydantic",
            &expected.artifacts,
            &package.artifacts,
        )?;
        crate::SchemaEmissionError::check_map(
            "Pydantic",
            "model map",
            &expected.model_paths,
            &package.model_paths,
        )?;
        crate::SchemaEmissionError::check_losses("Pydantic", &expected.losses, &package.losses)?;
    }
    import_json_schema_from(PYDANTIC_DIALECT, &package.source_schema_json, config)
        .map_err(|error| PydanticError::import("Pydantic", error))
}

fn definition_names(
    defs: &Object,
    routed: bool,
) -> Result<BTreeMap<String, String>, PydanticError> {
    let mut names = BTreeMap::new();
    let mut reverse = BTreeMap::<String, String>::new();
    // A key whose class name is reserved or already taken takes the first
    // free name of `<Name>Model`, `<Name>Model2`, …, in key order, so the
    // choice is deterministic; the package's source schema keeps every key.
    let reserved = reserved_type_names();
    for key in defs.keys() {
        let base = python_type_name(key, "SchemaModel");
        let taken = |name: &str| {
            reserved.contains(name) || (routed && name == "TypeAlias") || reverse.contains_key(name)
        };
        let mut name = base.clone();
        let mut index = 1_usize;
        while taken(&name) {
            name = if index == 1 {
                format!("{base}Model")
            } else {
                format!("{base}Model{index}")
            };
            index += 1;
        }
        reverse.insert(name.clone(), key.clone());
        names.insert(key.clone(), name);
    }
    Ok(names)
}

/// The composition a Pydantic annotation either enforces or leaves as a loss.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Composition {
    AllOf,
    OneOf,
    Contains,
}

struct Renderer<'a> {
    names: &'a BTreeMap<String, String>,
    defs: &'a Object,
    routed: bool,
    ledger: LossLedger,
    helpers: Vec<(String, String)>,
    helper_by_path: BTreeMap<SchemaPath, String>,
    used_names: BTreeSet<String>,
    /// Which definitions the runtime negation check evaluates exactly.
    negation: NegationSupport,
    /// Losses the audit found in a composition (`allOf`, `oneOf`, `contains`) that the
    /// runtime check may still enforce: `(code, path, note, enforcement key)`,
    /// recorded by [`Self::finish_losses`] unless [`Self::resolve_type`] enforced it.
    pending: Vec<(
        &'static str,
        SchemaPath,
        &'static str,
        (Composition, SchemaPath),
    )>,
    /// The enforcement keys of the compositions [`Self::resolve_type`] attached a
    /// runtime check for.
    enforced: BTreeSet<(Composition, SchemaPath)>,
}

impl<'a> Renderer<'a> {
    fn new(names: &'a BTreeMap<String, String>, defs: &'a Object, routed: bool) -> Self {
        let mut used_names: BTreeSet<String> = names.values().cloned().collect();
        used_names.extend(reserved_type_names().into_iter().map(str::to_owned));
        Self {
            names,
            defs,
            routed,
            ledger: LossLedger::new(),
            helpers: Vec::new(),
            helper_by_path: BTreeMap::new(),
            used_names,
            negation: NegationSupport::new(defs),
            pending: Vec::new(),
            enforced: BTreeSet::new(),
        }
    }

    /// Record every pending composition loss whose composition no field enforces.
    fn finish_losses(&mut self) {
        for (code, path, note, key) in std::mem::take(&mut self.pending) {
            if !self.enforced.contains(&key) {
                self.record(code, &path, note);
            }
        }
    }

    fn render_definition(
        &mut self,
        key: &str,
        class_name: &str,
        definition: &Value,
        schema_literal: &str,
        class_config: Option<&PydanticClassConfig>,
    ) -> Result<String, PydanticError> {
        let path = definition_path(key);

        if let Some(object) = definition.as_object()
            && is_record_definition(object)
        {
            return self.render_record(class_name, object, &path, schema_literal, class_config);
        }

        self.render_root(class_name, definition, &path, schema_literal, class_config)
    }

    fn render_record(
        &mut self,
        class_name: &str,
        definition: &Object,
        path: &SchemaPath,
        schema_literal: &str,
        class_config: Option<&PydanticClassConfig>,
    ) -> Result<String, PydanticError> {
        let properties = properties(definition, path)?;
        let required = required_names(definition, properties, path)?;
        let extra = extra_policy(definition, path)?;

        if matches!(
            definition.get("additionalProperties"),
            Some(Value::Object(_))
        ) {
            self.record(
                "inline-object-validation-widened",
                &path.child("additionalProperties"),
                "Pydantic BaseModel extra fields are retained, but their JSON Schema \
                 additionalProperties value schema is not enforced at runtime",
            );
        }

        let mut seen_fields = BTreeMap::<String, String>::new();
        let mut fields = String::new();
        for (property, schema) in properties {
            // Every field carries its property name as its alias, so two
            // properties that normalize alike (`@id` and `qudt:id` to `id`)
            // take `id` and `id_2`, in property order.
            let base = python_field_name(property);
            let mut field_name = base.clone();
            let mut index = 2_usize;
            while seen_fields.contains_key(&field_name) {
                field_name = format!("{base}_{index}");
                index += 1;
            }
            seen_fields.insert(field_name.clone(), property.clone());
            let property_path = path.child("properties").child(property);
            let runtime_type = self.resolve_type(schema, &property_path)?;
            let mut field_args = Vec::new();
            if !required.contains(property.as_str()) {
                field_args.push(if self.routed {
                    "default=cast(Any, None)".to_owned()
                } else {
                    "default=None".to_owned()
                });
            }
            if let Some(description) = schema.get("description").and_then(Value::as_str) {
                field_args.push(format!("description={}", python_string(description)));
            }
            field_args.push(format!("alias={}", python_string(property)));
            writeln!(
                fields,
                "    {field_name}: {runtime_type} = Field({})",
                field_args.join(", ")
            )
            .expect("writing generated Python to a String cannot fail");
        }

        let mut out = format!("class {class_name}({BASE_CLASS}):\n");
        if let Some(class_config) = class_config {
            writeln!(out, "    {}", python_string(class_config.docstring()))
                .expect("writing generated Python to a String cannot fail");
        } else if let Some(description) = definition.get("description").and_then(Value::as_str) {
            writeln!(out, "    {}", python_string(description))
                .expect("writing generated Python to a String cannot fail");
        }
        out.push_str("    model_config = ConfigDict(\n");
        writeln!(out, "        extra=\"{extra}\",")
            .expect("writing generated Python to a String cannot fail");
        if let Some(class_config) = class_config {
            writeln!(
                out,
                "        json_schema_extra={},",
                python_mapping(class_config.json_schema_extra())
            )
            .expect("writing generated Python to a String cannot fail");
        }
        out.push_str("    )\n");
        append_schema_surface(&mut out, schema_literal, self.routed);
        out.push('\n');
        if !fields.is_empty() {
            out.push_str(&fields);
            out.push('\n');
        }
        Ok(out)
    }

    fn render_root(
        &mut self,
        class_name: &str,
        definition: &Value,
        path: &SchemaPath,
        schema_literal: &str,
        class_config: Option<&PydanticClassConfig>,
    ) -> Result<String, PydanticError> {
        let mut out = String::new();
        let root_type = if let Some(values) = definition.get("enum").and_then(Value::as_array)
            && values.iter().all(Value::is_string)
        {
            let enum_name = format!("_{class_name}Value");
            out.push_str(&render_string_enum(&enum_name, values));
            if let Some(object) = definition.as_object() {
                apply_constraints(enum_name, object)
            } else {
                enum_name
            }
        } else {
            self.resolve_type(definition, path)?
        };

        if self.routed {
            let root_alias = format!("_{class_name}Root");
            writeln!(out, "if TYPE_CHECKING:")
                .expect("writing generated Python to a String cannot fail");
            writeln!(out, "    {root_alias}: TypeAlias = RootModel[{root_type}]")
                .expect("writing generated Python to a String cannot fail");
            writeln!(out, "else:").expect("writing generated Python to a String cannot fail");
            writeln!(
                out,
                "    {root_alias} = RootModel[ForwardRef({})]\n",
                python_string(&root_type)
            )
            .expect("writing generated Python to a String cannot fail");
            writeln!(out, "class {class_name}({root_alias}):")
                .expect("writing generated Python to a String cannot fail");
        } else {
            writeln!(
                out,
                "class {class_name}(RootModel[ForwardRef({})]):",
                python_string(&root_type)
            )
            .expect("writing generated Python to a String cannot fail");
        }
        if let Some(class_config) = class_config {
            writeln!(out, "    {}", python_string(class_config.docstring()))
                .expect("writing generated Python to a String cannot fail");
            out.push_str("    model_config = ConfigDict(\n");
            writeln!(
                out,
                "        json_schema_extra={},",
                python_mapping(class_config.json_schema_extra())
            )
            .expect("writing generated Python to a String cannot fail");
            out.push_str("    )\n");
        } else if let Some(description) = definition.get("description").and_then(Value::as_str) {
            writeln!(out, "    {}", python_string(description))
                .expect("writing generated Python to a String cannot fail");
        }
        append_schema_surface(&mut out, schema_literal, self.routed);
        out.push('\n');
        Ok(out)
    }

    fn resolve_type(&mut self, schema: &Value, path: &SchemaPath) -> Result<String, PydanticError> {
        match schema {
            Value::Bool(_) => Ok("Any".to_owned()),
            Value::Object(object) => {
                let (base, apply_outer_constraints) = if let Some(reference) = object.get("$ref") {
                    let reference = reference.as_str().ok_or_else(|| {
                        PydanticError::from(crate::SchemaEmissionError::keyword(
                            &format_args!("{path}/$ref"),
                            "a string",
                            reference,
                        ))
                    })?;
                    let key = reference_key(reference).ok_or_else(|| {
                        PydanticError::from(crate::SchemaEmissionError::indirect_reference(
                            &format_args!("{path}/$ref"),
                            reference,
                        ))
                    })?;
                    let resolved = self.names.get(&key).cloned().ok_or_else(|| {
                        PydanticError::new(format!("{path}/$ref targets missing key {key:?}"))
                    })?;
                    (resolved, true)
                } else if let Some(values) = object.get("enum").and_then(Value::as_array) {
                    (self.resolve_enum(values, path)?, true)
                } else if let Some(value) = object.get("const") {
                    (self.resolve_const(value, path)?, true)
                } else if let Some(branches) = object.get("anyOf").and_then(Value::as_array) {
                    (
                        self.resolve_composed_union(branches, object, &path.child("anyOf"))?,
                        false,
                    )
                } else if let Some(branches) = object.get("oneOf").and_then(Value::as_array) {
                    (
                        self.resolve_composed_union(branches, object, &path.child("oneOf"))?,
                        false,
                    )
                } else if let Some(branches) = object.get("allOf").and_then(Value::as_array) {
                    if let Some(first) = branches.first() {
                        (
                            self.resolve_type(first, &path.child("allOf").child("0"))?,
                            false,
                        )
                    } else {
                        ("Any".to_owned(), false)
                    }
                } else {
                    (self.resolve_declared_type(object, path)?, true)
                };
                let resolved = if apply_outer_constraints {
                    apply_constraints(base, object)
                } else {
                    base
                };
                let resolved = match object.get("not") {
                    Some(negand) if self.negation.supports(negand, self.defs) => {
                        let negand = rewrite_references(negand, self.names)?;
                        format!(
                            "Annotated[{resolved}, BeforeValidator(_purrdf_rejects({}, \
                             _PURRDF_DEFS))]",
                            python_value(&negand)
                        )
                    }
                    _ => resolved,
                };
                // The compositions a Pydantic annotation cannot state — every branch
                // of `allOf`, exactly one of `oneOf`, a member meeting `contains` —
                // are the runtime check's, over the raw JSON input, when its closed
                // keyword table evaluates them.
                let required: Map<String, Value> =
                    ["allOf", "oneOf", "contains", "minContains", "maxContains"]
                        .into_iter()
                        .filter_map(|key| {
                            object.get(key).map(|value| (key.to_owned(), value.clone()))
                        })
                        .collect();
                let required = crate::json_model::object(required);
                Ok(
                    if required
                        .as_object()
                        .is_some_and(|required| !required.is_empty())
                        && self.negation.supports(&required, self.defs)
                    {
                        for (key, marker) in [
                            ("allOf", Composition::AllOf),
                            ("oneOf", Composition::OneOf),
                            ("contains", Composition::Contains),
                        ] {
                            if object.contains_key(key) {
                                self.enforced.insert((marker, path.clone()));
                            }
                        }
                        let required = rewrite_references(&required, self.names)?;
                        format!(
                            "Annotated[{resolved}, BeforeValidator(_purrdf_requires({}, \
                             _PURRDF_DEFS))]",
                            python_value(&required)
                        )
                    } else {
                        resolved
                    },
                )
            }
            _ => Err(crate::SchemaEmissionError::keyword(
                &format_args!("{path}"),
                "a JSON Schema object or boolean",
                schema,
            )
            .into()),
        }
    }

    fn resolve_declared_type(
        &mut self,
        object: &Object,
        path: &SchemaPath,
    ) -> Result<String, PydanticError> {
        let Some(declared) = object.get("type") else {
            if object.contains_key("properties") || object.contains_key("additionalProperties") {
                return self.resolve_object(object, path);
            }
            return Ok("Any".to_owned());
        };

        match declared {
            Value::String(kind) => self.resolve_type_name(kind, object, path),
            Value::Array(kinds) => {
                let mut resolved = Vec::with_capacity(kinds.len());
                for (index, kind) in kinds.iter().enumerate() {
                    let kind = kind.as_str().ok_or_else(|| {
                        PydanticError::from(crate::SchemaEmissionError::keyword(
                            &format_args!("{path}/type/{index}"),
                            "a string",
                            kind,
                        ))
                    })?;
                    let mut branch = object.clone();
                    crate::json_model::insert_sorted(
                        &mut branch,
                        "type".to_owned(),
                        Value::String(kind.to_owned()),
                    );
                    let base = self.resolve_type_name(kind, &branch, path)?;
                    resolved.push(apply_constraints(base, &branch));
                }
                Ok(join_union(resolved))
            }
            _ => Err(crate::SchemaEmissionError::keyword(
                &format_args!("{path}/type"),
                "a string or array of strings",
                declared,
            )
            .into()),
        }
    }

    fn resolve_type_name(
        &mut self,
        kind: &str,
        object: &Object,
        path: &SchemaPath,
    ) -> Result<String, PydanticError> {
        match kind {
            "null" => Ok("None".to_owned()),
            "boolean" => Ok("StrictBool".to_owned()),
            "integer" => Ok("StrictInt".to_owned()),
            "number" => {
                Ok("Annotated[StrictFloat, Field(allow_inf_nan=False)] | StrictInt".to_owned())
            }
            "string" => Ok(match object.get("format").and_then(Value::as_str) {
                Some("date-time") => temporal_type("datetime"),
                Some("date") => temporal_type("date"),
                Some("time") => temporal_type("time"),
                _ => "StrictStr".to_owned(),
            }),
            "array" => {
                let always = Value::Bool(true);
                let items = object.get("items").unwrap_or(&always);
                let item_type = self.resolve_type(items, &path.child("items"))?;
                Ok(format!("list[{item_type}]"))
            }
            "object" => self.resolve_object(object, path),
            other => Err(crate::SchemaEmissionError::UnknownType {
                path: purrdf_lex::allocation::Memory::new(&mut purrdf_lex::allocation::Resident)
                    .format(&path.child("type"))?,
                name: purrdf_lex::allocation::Memory::new(&mut purrdf_lex::allocation::Resident)
                    .string(other)?,
            }
            .into()),
        }
    }

    fn resolve_object(
        &mut self,
        object: &Object,
        path: &SchemaPath,
    ) -> Result<String, PydanticError> {
        let properties = properties(object, path)?;
        if properties.is_empty() {
            return match object.get("additionalProperties") {
                Some(Value::Bool(false)) => self.render_typed_dict(object, path),
                Some(Value::Object(schema)) => {
                    let value_type = self.resolve_type(
                        &Value::Object(schema.clone()),
                        &path.child("additionalProperties"),
                    )?;
                    Ok(format!("dict[StrictStr, {value_type}]"))
                }
                Some(Value::Bool(true)) | None => Ok("dict[StrictStr, Any]".to_owned()),
                Some(value) => Err(crate::SchemaEmissionError::keyword(
                    &format_args!("{path}/additionalProperties"),
                    "a boolean or schema",
                    value,
                )
                .into()),
            };
        }
        self.render_typed_dict(object, path)
    }

    fn render_typed_dict(
        &mut self,
        object: &Object,
        path: &SchemaPath,
    ) -> Result<String, PydanticError> {
        if let Some(name) = self.helper_by_path.get(path) {
            return Ok(name.clone());
        }
        let name = self.allocate_helper_name(path);
        self.helper_by_path.insert(path.clone(), name.clone());

        let properties = properties(object, path)?;
        let required = required_names(object, properties, path)?;
        let mut runtime_fields = Vec::with_capacity(properties.len());
        let mut static_fields = Vec::with_capacity(properties.len());
        for (property, schema) in properties {
            let child_path = path.child("properties").child(property);
            let child_type = self.resolve_type(schema, &child_path)?;
            let marker = if required.contains(property.as_str()) {
                "Required"
            } else {
                "NotRequired"
            };
            runtime_fields.push(format!(
                "{}: {marker}[ForwardRef({})]",
                python_string(property),
                python_string(&child_type)
            ));
            static_fields.push(format!(
                "{}: {marker}[{child_type}]",
                python_string(property)
            ));
        }
        let policy = extra_policy(object, path)?;
        if matches!(object.get("additionalProperties"), Some(Value::Object(_))) {
            self.record(
                "inline-object-validation-widened",
                &path.child("additionalProperties"),
                "A TypedDict with named properties cannot enforce the value schema of arbitrary \
                 additional keys; those keys remain allowed and the exact rule remains on the \
                 JSON-schema surface",
            );
        }

        let declaration = if self.routed {
            format!(
                "if TYPE_CHECKING:\n    {name} = TypedDict({}, {{{}}})\nelse:\n    {name} = \
                 TypedDict({}, {{{}}})\nsetattr({name}, \"__pydantic_config__\", \
                 ConfigDict(extra=\"{policy}\"))\n",
                python_string(&name),
                static_fields.join(", "),
                python_string(&name),
                runtime_fields.join(", ")
            )
        } else {
            format!(
                "{name} = TypedDict({}, {{{}}})\n{name}.__pydantic_config__ = \
                 ConfigDict(extra=\"{policy}\")\n",
                python_string(&name),
                runtime_fields.join(", ")
            )
        };
        self.helpers.push((name.clone(), declaration));
        Ok(name)
    }

    fn resolve_enum(
        &mut self,
        values: &[Value],
        path: &SchemaPath,
    ) -> Result<String, PydanticError> {
        if values.is_empty() {
            return Ok("Never".to_owned());
        }
        let mut variants = Vec::with_capacity(values.len());
        let mut scalars = Vec::new();
        for (index, value) in values.iter().enumerate() {
            match value {
                Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {
                    scalars.push(python_value(value));
                }
                Value::Object(member) => {
                    let member_schema = enum_object_schema(member);
                    variants.push(
                        self.resolve_type(&member_schema, &path.child("enum").child_index(index))?,
                    );
                }
                Value::Array(_) => {
                    self.record(
                        "keyword-validation-dropped",
                        &path.child("enum").child_index(index),
                        "A JSON array enum member is not a legal Python Literal parameter; the \
                         exact member remains on model_json_schema()",
                    );
                    variants.push("list[Any]".to_owned());
                }
            }
        }
        if !scalars.is_empty() {
            variants.push(format!("Literal[{}]", scalars.join(", ")));
        }
        Ok(join_union(variants))
    }

    fn resolve_const(&mut self, value: &Value, path: &SchemaPath) -> Result<String, PydanticError> {
        match value {
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {
                Ok(format!("Literal[{}]", python_value(value)))
            }
            Value::Object(member) => {
                self.resolve_type(&enum_object_schema(member), &path.child("const"))
            }
            Value::Array(_) => {
                self.record(
                    "keyword-validation-dropped",
                    &path.child("const"),
                    "A JSON array const is not a legal Python Literal parameter; runtime \
                     validation retains only the array carrier",
                );
                Ok("list[Any]".to_owned())
            }
        }
    }

    fn resolve_composed_union(
        &mut self,
        branches: &[Value],
        parent: &Object,
        path: &SchemaPath,
    ) -> Result<String, PydanticError> {
        let mut types = Vec::with_capacity(branches.len());
        for (index, branch) in branches.iter().enumerate() {
            let branch_path = path.child_index(index);
            let (augmented, merge_conflict) = branch_with_parent_constraints(branch, parent);
            if merge_conflict {
                self.record(
                    "keyword-validation-dropped",
                    &branch_path,
                    "A composed branch and its parent carry overlapping assertion keywords that \
                     cannot both be represented by one Pydantic Field annotation",
                );
            }
            if augmented == *branch
                && has_runtime_constraints(parent)
                && branch
                    .as_object()
                    .is_some_and(|object| object.contains_key("$ref"))
            {
                self.record(
                    "keyword-validation-dropped",
                    &branch_path,
                    "A sibling assertion on a composed $ref cannot be assigned to a concrete \
                     Pydantic runtime carrier; it remains on model_json_schema()",
                );
            }
            types.push(self.resolve_type(&augmented, &branch_path)?);
        }
        Ok(join_union(types))
    }

    fn allocate_helper_name(&mut self, path: &SchemaPath) -> String {
        let raw = format!("Inline {path} Object");
        let mut stem = format!("_{}", python_type_name(&raw, "InlineObject"));
        if stem.len() > 112 {
            stem = format!("_InlineObject{:016x}", fnv1a64(path.to_string().as_bytes()));
        }
        let mut candidate = stem.clone();
        let mut suffix = 2_u32;
        while self.used_names.contains(&candidate) {
            candidate = format!("{stem}{suffix}");
            suffix += 1;
        }
        self.used_names.insert(candidate.clone());
        candidate
    }

    fn audit_schema(&mut self, schema: &Value, path: &SchemaPath) -> Result<(), PydanticError> {
        let Value::Object(object) = schema else {
            if schema == &Value::Bool(false) {
                self.record(
                    "keyword-validation-dropped",
                    path,
                    "The false JSON Schema rejects every value; no stable Pydantic annotation \
                     represents an uninhabited JSON carrier",
                );
            }
            return Ok(());
        };

        if object.contains_key("oneOf") {
            self.pending.push((
                "one-of-validation-widened",
                path.child("oneOf"),
                "Pydantic's runtime union accepts any matching branch and cannot enforce \
                 exactly-one branch semantics",
                (Composition::OneOf, path.clone()),
            ));
        }
        if object.contains_key("anyOf")
            && [
                "$ref",
                "enum",
                "const",
                "type",
                "properties",
                "required",
                "additionalProperties",
            ]
            .iter()
            .any(|keyword| object.contains_key(keyword))
        {
            self.record(
                "intersection-validation-widened",
                &path.child("anyOf"),
                "JSON Schema anyOf is conjunctive with its structural siblings; the emitted \
                 Pydantic union cannot prove or enforce that general intersection",
            );
        }
        if object.contains_key("allOf") {
            self.pending.push((
                "intersection-validation-widened",
                path.child("allOf"),
                "Pydantic annotations cannot express a general JSON Schema intersection",
                (Composition::AllOf, path.clone()),
            ));
        }
        if let Some(negand) = object.get("not")
            && !self.negation.supports(negand, self.defs)
        {
            self.record(
                "negation-validation-dropped",
                &path.child("not"),
                "The negated schema uses a keyword outside the runtime negation check's closed \
                 table (a regex-selected key, key names, dependencies, evaluation state, a \
                 format, content, a non-integer multipleOf, or a pattern outside the common \
                 grammar); the exact assertion remains on model_json_schema()",
            );
        }
        if object.contains_key("if") || object.contains_key("then") || object.contains_key("else") {
            self.record(
                "conditional-validation-dropped",
                path,
                "Pydantic annotations cannot express JSON Schema if/then/else dependent \
                 validation",
            );
        }
        if object.contains_key("contains")
            || object.contains_key("minContains")
            || object.contains_key("maxContains")
        {
            self.pending.push((
                "array-contains-validation-dropped",
                path.clone(),
                "Pydantic list annotations cannot enforce JSON Schema contains cardinality",
                (Composition::Contains, path.clone()),
            ));
        }
        if let Some(format) = object.get("format").and_then(Value::as_str) {
            let note = if matches!(format, "date-time" | "date" | "time") {
                "the JSON Schema format maps to a standard-library temporal type, but \
                 Pydantic's parser is not byte-identical to JSON Schema format validation; the \
                 exact assertion remains on model_json_schema()"
            } else {
                "the JSON Schema format is retained on model_json_schema() while the runtime \
                 carrier is a strict string"
            };
            self.record_detailed(
                "format-validation-widened",
                &path.child("format"),
                note,
                vec![purrdf_core::LossDetail::identifier("format", format)],
            );
        }
        if let Some(value) = object.get("pattern") {
            let pattern = value.as_str().ok_or_else(|| {
                PydanticError::from(crate::SchemaEmissionError::keyword(
                    &format_args!("{path}/pattern"),
                    "a string",
                    value,
                ))
            })?;
            if !runtime_pattern_supported(pattern) {
                return Err(crate::SchemaEmissionError::UnsupportedPattern {
                    path: purrdf_lex::allocation::Memory::new(
                        &mut purrdf_lex::allocation::Resident,
                    )
                    .format(&format_args!("{path}/pattern"))?,
                    pattern: purrdf_lex::allocation::Memory::new(
                        &mut purrdf_lex::allocation::Resident,
                    )
                    .string(pattern)?,
                }
                .into());
            }
        }
        if is_temporal_format(object) {
            for keyword in ["minLength", "maxLength", "pattern"] {
                if object.contains_key(keyword) {
                    self.record(
                        "keyword-validation-dropped",
                        &path.child(keyword),
                        "A JSON Schema lexical string assertion cannot run after the generated \
                         Pydantic temporal parser; the exact assertion remains on \
                         model_json_schema()",
                    );
                }
            }
        }
        if has_runtime_constraints(object) {
            let type_is_union = object.get("type").is_some_and(Value::is_array);
            let constraints_are_distributed =
                object.contains_key("anyOf") || object.contains_key("oneOf");
            let type_is_missing = !object.contains_key("type");
            let union_is_shadowed = type_is_union
                && ["$ref", "enum", "const"]
                    .iter()
                    .any(|keyword| object.contains_key(keyword));
            if union_is_shadowed || (type_is_missing && !constraints_are_distributed) {
                self.record(
                    "keyword-validation-dropped",
                    path,
                    "Type-conditional JSON Schema assertions cannot be attached safely to this \
                     untyped or shadowed multi-type Pydantic carrier; they remain on \
                     model_json_schema()",
                );
            }
        }

        for key in object.keys() {
            if !known_schema_keyword(key) && !is_annotation_keyword(key) {
                self.record(
                    "keyword-validation-dropped",
                    &path.child(key),
                    "the JSON Schema assertion keyword at this path is preserved on \
                     model_json_schema() but has no emitted runtime validator",
                );
            }
        }

        for key in schema_map_keywords() {
            if let Some(children) = object.get(key).and_then(Value::as_object) {
                for (child_key, child) in children {
                    self.audit_schema(child, &path.child(key).child(child_key))?;
                }
            }
        }
        for key in schema_array_keywords() {
            if let Some(children) = object.get(key).and_then(Value::as_array) {
                for (index, child) in children.iter().enumerate() {
                    self.audit_schema(child, &path.child(key).child_index(index))?;
                }
            }
        }
        for key in schema_single_keywords() {
            if let Some(child) = object.get(key) {
                // Boolean additionalProperties is enforced by the model
                // extra policy; only its schema form needs a nested audit.
                if *key == "additionalProperties" && child.is_boolean() {
                    continue;
                }
                self.audit_schema(child, &path.child(key))?;
            }
        }
        Ok(())
    }

    fn record(&mut self, code: &str, path: &SchemaPath, note: &'static str) {
        self.record_detailed(code, path, note, Vec::new());
    }

    /// Record a loss whose occurrence carries typed facts beyond its path.
    fn record_detailed(
        &mut self,
        code: &str,
        path: &SchemaPath,
        note: &'static str,
        detail: Vec<purrdf_core::LossDetail>,
    ) {
        self.ledger.record(LossEntry {
            code: code.to_owned().into(),
            from: "json-schema".into(),
            to: PYDANTIC_DIALECT.into(),
            note: note.into(),
            site: purrdf_core::LossSite::Stage {
                name: "pydantic-emitter".to_owned(),
            },
            subject: path.to_loss_subject(),
            detail,
        });
    }

    fn finish_models(
        &self,
        docstring: &str,
        defs_literal: &str,
        definitions: &[String],
        exports: &[String],
    ) -> String {
        let mut out = String::new();
        out.push_str(&python_string(docstring));
        out.push_str("\nfrom __future__ import annotations\n\n");
        out.push_str("import math\n");
        out.push_str("from copy import deepcopy\n");
        out.push_str("from datetime import date, datetime, time\n");
        out.push_str("from enum import StrEnum\n");
        out.push_str("from fractions import Fraction\n");
        out.push_str("from collections.abc import Callable\n");
        out.push_str("from typing import Annotated, Any, ClassVar, ForwardRef, Literal, Never\n\n");
        out.push_str("from pydantic import (\n");
        out.push_str("    BeforeValidator,\n    ConfigDict,\n    Field,\n    RootModel,\n");
        out.push_str("    StrictBool,\n    StrictFloat,\n    StrictInt,\n    StrictStr,\n");
        out.push_str("    TypeAdapter,\n    ValidationError,\n");
        out.push_str(")\n");
        out.push_str("from typing_extensions import NotRequired, Required, TypedDict\n\n");
        writeln!(out, "from .{BASE_MODULE} import {BASE_CLASS}\n\n")
            .expect("writing generated Python to a String cannot fail");
        out.push_str("def _purrdf_temporal_input(value: Any) -> Any:\n");
        out.push_str("    if not isinstance(value, str):\n");
        out.push_str(
            "        raise ValueError(\"temporal values require a JSON string carrier\")\n",
        );
        out.push_str("    return value\n\n\n");
        out.push_str(UNIQUE_ITEMS_HELPER);
        out.push_str(NEGATION_HELPER);
        writeln!(out, "_PURRDF_DEFS = {defs_literal}\n")
            .expect("writing generated Python to a String cannot fail");

        for (_, helper) in &self.helpers {
            out.push_str(helper);
            out.push_str("\n\n");
        }
        for definition in definitions {
            out.push_str(definition);
            out.push('\n');
        }

        if !exports.is_empty() {
            out.push_str("_REBUILD_NAMESPACE = dict(globals())\n");
            out.push_str("for _model in (");
            for name in exports {
                out.push_str(name);
                out.push_str(", ");
            }
            out.push_str("):\n");
            out.push_str(
                "    _model.model_rebuild(force=True, _types_namespace=_REBUILD_NAMESPACE)\n",
            );
        }
        finish_text(out)
    }
}

fn append_schema_surface(out: &mut String, schema_literal: &str, routed: bool) {
    writeln!(
        out,
        "    __purrdf_schema__: ClassVar[Any] = {schema_literal}"
    )
    .expect("writing generated Python to a String cannot fail");
    out.push_str("\n    @classmethod\n");
    if routed {
        out.push_str("    def model_json_schema(cls, *args: Any, **kwargs: Any) -> Any:\n");
    } else {
        out.push_str("    def model_json_schema(cls, **kwargs: Any) -> Any:\n");
    }
    out.push_str("        schema = deepcopy(cls.__purrdf_schema__)\n");
    out.push_str("        if isinstance(schema, dict):\n");
    out.push_str("            schema[\"$defs\"] = deepcopy(_PURRDF_DEFS)\n");
    out.push_str("        return schema\n");
}

fn properties<'a>(object: &'a Object, path: &SchemaPath) -> Result<&'a Object, PydanticError> {
    match object.get("properties") {
        Some(Value::Object(properties)) => Ok(properties),
        Some(value) => Err(crate::SchemaEmissionError::keyword(
            &format_args!("{path}/properties"),
            "an object",
            value,
        )
        .into()),
        None => {
            static EMPTY: std::sync::OnceLock<Object> = std::sync::OnceLock::new();
            Ok(EMPTY.get_or_init(Object::new))
        }
    }
}

fn required_names(
    object: &Object,
    properties: &Object,
    path: &SchemaPath,
) -> Result<BTreeSet<String>, PydanticError> {
    let mut required = BTreeSet::new();
    let Some(values) = object.get("required") else {
        return Ok(required);
    };
    let values = values.as_array().ok_or_else(|| {
        PydanticError::from(crate::SchemaEmissionError::keyword(
            &format_args!("{path}/required"),
            "an array",
            values,
        ))
    })?;
    for (index, value) in values.iter().enumerate() {
        let name = value.as_str().ok_or_else(|| {
            PydanticError::from(crate::SchemaEmissionError::keyword(
                &format_args!("{path}/required/{index}"),
                "a string",
                value,
            ))
        })?;
        if !properties.contains_key(name) {
            return Err(crate::SchemaEmissionError::MissingProperty {
                path: purrdf_lex::allocation::Memory::new(&mut purrdf_lex::allocation::Resident)
                    .format(&format_args!("{path}/required"))?,
                index,
                name: purrdf_lex::allocation::Memory::new(&mut purrdf_lex::allocation::Resident)
                    .string(name)?,
            }
            .into());
        }
        required.insert(name.to_owned());
    }
    Ok(required)
}

fn extra_policy(object: &Object, path: &SchemaPath) -> Result<&'static str, PydanticError> {
    match object.get("additionalProperties") {
        Some(Value::Bool(false)) => Ok("forbid"),
        Some(Value::Bool(true) | Value::Object(_)) | None => Ok("allow"),
        Some(value) => Err(crate::SchemaEmissionError::keyword(
            &format_args!("{path}/additionalProperties"),
            "a boolean or schema",
            value,
        )
        .into()),
    }
}

fn is_record_definition(object: &Object) -> bool {
    let property_count = object
        .get("properties")
        .and_then(Value::as_object)
        .map_or(0, Object::len);
    property_count > 0
        || object.get("additionalProperties") == Some(&Value::Bool(false))
        || object
            .get("required")
            .and_then(Value::as_array)
            .is_some_and(|required| !required.is_empty())
}

fn apply_constraints(base: String, object: &Object) -> String {
    let mut arguments = Vec::new();
    let declared_type = object.get("type").and_then(Value::as_str);
    if matches!(declared_type, Some("integer" | "number")) {
        for (keyword, pydantic) in [
            ("minimum", "ge"),
            ("maximum", "le"),
            ("exclusiveMinimum", "gt"),
            ("exclusiveMaximum", "lt"),
            ("multipleOf", "multiple_of"),
        ] {
            if let Some(value) = object.get(keyword).and_then(Value::as_number) {
                arguments.push(format!("{pydantic}={value}"));
            }
        }
    }
    let mut validators = Vec::new();
    if declared_type == Some("array") {
        for (keyword, pydantic) in [("minItems", "min_length"), ("maxItems", "max_length")] {
            if let Some(value) = object.get(keyword).and_then(Value::as_u64) {
                arguments.push(format!("{pydantic}={value}"));
            }
        }
        if object.get("uniqueItems") == Some(&Value::Bool(true)) {
            validators.push("BeforeValidator(_purrdf_unique_items)");
        }
    } else if declared_type == Some("string") && !is_temporal_format(object) {
        for (keyword, pydantic) in [("minLength", "min_length"), ("maxLength", "max_length")] {
            if let Some(value) = object.get(keyword).and_then(Value::as_u64) {
                arguments.push(format!("{pydantic}={value}"));
            }
        }
        if let Some(pattern) = object.get("pattern").and_then(Value::as_str)
            && runtime_pattern_supported(pattern)
        {
            arguments.push(format!("pattern={}", python_string(pattern)));
        }
    }
    let mut metadata = Vec::new();
    if !arguments.is_empty() {
        metadata.push(format!("Field({})", arguments.join(", ")));
    }
    metadata.extend(validators.into_iter().map(str::to_owned));
    if metadata.is_empty() {
        base
    } else {
        format!("Annotated[{base}, {}]", metadata.join(", "))
    }
}

fn temporal_type(kind: &str) -> String {
    format!("Annotated[{kind}, BeforeValidator(_purrdf_temporal_input)]")
}

fn is_temporal_format(object: &Object) -> bool {
    matches!(
        object.get("format").and_then(Value::as_str),
        Some("date-time" | "date" | "time")
    )
}

/// The shared grammar check proves equal accepted languages under Unicode
/// ECMA-262 and Rust regex semantics; compilation alone cannot establish that.
fn runtime_pattern_supported(pattern: &str) -> bool {
    purrdf_core::xsd_regex::ecma_262_rust_compatible(pattern)
}

/// Which `$defs` the runtime negation check ([`NEGATION_HELPER`]) evaluates
/// exactly: those from which no definition with a keyword outside its closed
/// table is reachable through `$ref`.
///
/// Built once per emission. Each definition's own keywords are judged once,
/// and the definitions that reach an unsupported one are found by one walk
/// back along the references, so the cost is linear in the definitions and
/// their references. A walk that re-judged a definition along every reference
/// path to it took time exponential in a chain of definitions that reference
/// each other (an ontology's existentials over the next class).
struct NegationSupport {
    unsupported: BTreeSet<String>,
}

impl NegationSupport {
    fn new(defs: &Object) -> Self {
        let mut referrers: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut pending: Vec<String> = Vec::new();
        for (key, definition) in defs {
            let mut references = Vec::new();
            if !negation_keywords_supported(definition, defs, &mut references) {
                pending.push(key.clone());
            }
            for reference in references {
                referrers.entry(reference).or_default().push(key.clone());
            }
        }
        let mut unsupported = BTreeSet::new();
        while let Some(key) = pending.pop() {
            if !unsupported.insert(key.clone()) {
                continue;
            }
            if let Some(from) = referrers.get(&key) {
                pending.extend(from.iter().cloned());
            }
        }
        Self { unsupported }
    }

    /// Whether the runtime negation check evaluates `schema` exactly: every
    /// keyword, through every subschema and `$defs` reference, is in its
    /// closed table.
    fn supports(&self, schema: &Value, defs: &Object) -> bool {
        let mut references = Vec::new();
        negation_keywords_supported(schema, defs, &mut references)
            && references
                .iter()
                .all(|reference| !self.unsupported.contains(reference))
    }
}

/// Whether every keyword of `schema` and its subschemas, not following `$ref`,
/// is in the runtime negation check's closed table; each `$defs` key a `$ref`
/// names is pushed onto `references`. A `$ref` to no definition is
/// unsupported.
fn negation_keywords_supported(
    schema: &Value,
    defs: &Object,
    references: &mut Vec<String>,
) -> bool {
    let Value::Object(object) = schema else {
        return schema.is_boolean();
    };
    let subschemas_supported = |value: &Value, references: &mut Vec<String>| match value {
        Value::Array(branches) => branches
            .iter()
            .all(|branch| negation_keywords_supported(branch, defs, references)),
        other => negation_keywords_supported(other, defs, references),
    };
    for (keyword, argument) in object {
        let supported = match keyword.as_str() {
            "$ref" => {
                let Some(key) = argument.as_str().and_then(reference_key) else {
                    return false;
                };
                if !defs.contains_key(&key) {
                    return false;
                }
                references.push(key);
                true
            }
            "type" | "const" | "enum" | "required" | "minProperties" | "maxProperties"
            | "minItems" | "maxItems" | "uniqueItems" | "minContains" | "maxContains"
            | "minLength" | "maxLength" | "minimum" | "maximum" | "exclusiveMinimum"
            | "exclusiveMaximum" => true,
            "multipleOf" => argument.is_i64() || argument.is_u64(),
            "pattern" => argument.as_str().is_some_and(runtime_pattern_supported),
            "not" | "if" | "then" | "else" | "items" | "contains" | "additionalProperties" => {
                !argument.is_array() && subschemas_supported(argument, references)
            }
            "allOf" | "anyOf" | "oneOf" | "prefixItems" => {
                argument.is_array() && subschemas_supported(argument, references)
            }
            "properties" => argument.as_object().is_some_and(|properties| {
                properties
                    .values()
                    .all(|child| negation_keywords_supported(child, defs, references))
            }),
            other => is_annotation_keyword(other) && other != "$defs",
        };
        if !supported {
            return false;
        }
    }
    true
}

fn has_schema_type(object: &Object, expected: &str) -> bool {
    match object.get("type") {
        Some(Value::String(kind)) => kind == expected,
        Some(Value::Array(kinds)) => kinds.iter().any(|kind| kind.as_str() == Some(expected)),
        _ => false,
    }
}

fn has_numeric_schema_type(object: &Object) -> bool {
    has_schema_type(object, "integer") || has_schema_type(object, "number")
}

fn branch_with_parent_constraints(branch: &Value, parent: &Object) -> (Value, bool) {
    let Some(branch_object) = branch.as_object() else {
        return (branch.clone(), false);
    };
    let nested_composition = branch_object.contains_key("anyOf")
        || branch_object.contains_key("oneOf")
        || branch_object.contains_key("allOf");
    let mut augmented = branch_object.clone();
    let mut conflict = false;

    for &key in runtime_constraint_keys() {
        let Some(value) = parent.get(key) else {
            continue;
        };
        let applies = nested_composition
            || match key {
                "minLength" | "maxLength" | "pattern" | "format" => {
                    has_schema_type(branch_object, "string")
                }
                "minItems" | "maxItems" | "uniqueItems" => has_schema_type(branch_object, "array"),
                "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum" | "multipleOf" => {
                    has_numeric_schema_type(branch_object)
                }
                _ => false,
            };
        if !applies {
            continue;
        }
        if augmented.contains_key(key) {
            conflict = true;
        } else {
            crate::json_model::insert_sorted(&mut augmented, key.to_owned(), value.clone());
        }
    }
    (Value::Object(augmented), conflict)
}

fn has_runtime_constraints(object: &Object) -> bool {
    runtime_constraint_keys()
        .iter()
        .any(|key| object.contains_key(key))
}

fn runtime_constraint_keys() -> &'static [&'static str] {
    &[
        "minimum",
        "maximum",
        "exclusiveMinimum",
        "exclusiveMaximum",
        "multipleOf",
        "minLength",
        "maxLength",
        "pattern",
        "minItems",
        "maxItems",
        "uniqueItems",
        "format",
    ]
}

fn enum_object_schema(member: &Object) -> Value {
    let mut properties = Map::new();
    let mut required = Vec::new();
    for (key, value) in member {
        let mut constraint = Map::new();
        constraint.insert("const".to_owned(), value.clone());
        properties.insert(key.clone(), crate::json_model::object(constraint));
        required.push(Value::String(key.clone()));
    }
    let mut schema = Map::new();
    schema.insert("type".to_owned(), Value::String("object".to_owned()));
    schema.insert(
        "properties".to_owned(),
        crate::json_model::object(properties),
    );
    schema.insert("required".to_owned(), Value::Array(required));
    schema.insert("additionalProperties".to_owned(), Value::Bool(false));
    crate::json_model::object(schema)
}

fn render_string_enum(name: &str, values: &[Value]) -> String {
    let mut out = format!("class {name}(StrEnum):\n");
    if values.is_empty() {
        out.push_str("    pass\n\n");
        return out;
    }
    let mut used = BTreeSet::new();
    for value in values {
        let text = value
            .as_str()
            .expect("render_string_enum is called only for string enum values");
        let stem = python_type_name(local_token(text), "Value");
        let mut member = stem.clone();
        let mut suffix = 2_u32;
        while used.contains(&member) {
            member = format!("{stem}{suffix}");
            suffix += 1;
        }
        used.insert(member.clone());
        writeln!(out, "    {member} = {}", python_string(text))
            .expect("writing generated Python to a String cannot fail");
    }
    out.push('\n');
    out
}

fn render_base(docstring: &str) -> String {
    let mut out = String::new();
    out.push_str(&python_string(docstring));
    out.push_str("\nfrom __future__ import annotations\n\n");
    out.push_str("from pydantic import BaseModel, ConfigDict\n\n\n");
    writeln!(out, "class {BASE_CLASS}(BaseModel):")
        .expect("writing generated Python to a String cannot fail");
    out.push_str("    model_config = ConfigDict(\n");
    out.push_str("        populate_by_name=False,\n");
    out.push_str("    )\n");
    finish_text(out)
}

fn render_routed_base(docstring: &str) -> String {
    let mut out = String::new();
    out.push_str(&python_string(docstring));
    out.push_str("\nfrom __future__ import annotations\n\n");
    out.push_str("import math\n");
    out.push_str("from datetime import date, datetime, time\n");
    out.push_str("from enum import StrEnum\n");
    out.push_str("from fractions import Fraction\n");
    out.push_str("from collections.abc import Callable\n");
    out.push_str(
        "from typing import Annotated, Any, ClassVar, ForwardRef, Literal, Never, TypeAlias, cast\n\n",
    );
    out.push_str("from pydantic import (\n");
    out.push_str(
        "    BaseModel,\n    BeforeValidator,\n    ConfigDict,\n    Field,\n    RootModel,\n",
    );
    out.push_str("    StrictBool,\n    StrictFloat,\n    StrictInt,\n    StrictStr,\n");
    out.push_str("    TypeAdapter,\n    ValidationError,\n");
    out.push_str(")\n");
    out.push_str("from typing_extensions import NotRequired, Required, TypedDict\n\n\n");
    writeln!(out, "class {BASE_CLASS}(BaseModel):")
        .expect("writing generated Python to a String cannot fail");
    out.push_str("    model_config = ConfigDict(\n");
    out.push_str("        populate_by_name=False,\n");
    out.push_str("    )\n\n\n");
    out.push_str("def _purrdf_temporal_input(value: Any) -> Any:\n");
    out.push_str("    if not isinstance(value, str):\n");
    out.push_str("        raise ValueError(\"temporal values require a JSON string carrier\")\n");
    out.push_str("    return value\n\n\n");
    out.push_str(UNIQUE_ITEMS_HELPER);
    out.push_str(NEGATION_HELPER);
    out.push_str("_PURRDF_RUNTIME_TYPES: dict[str, Any] = {\n");
    for name in routed_runtime_names() {
        writeln!(out, "    {}: {name},", python_string(name))
            .expect("writing generated Python to a String cannot fail");
    }
    out.push_str("}\n\n");
    out.push_str("__all__ = (\n");
    for name in routed_runtime_names() {
        writeln!(out, "    {},", python_string(name))
            .expect("writing generated Python to a String cannot fail");
    }
    out.push_str("    \"_PURRDF_RUNTIME_TYPES\",\n");
    out.push_str(")\n");
    finish_text(out)
}

fn routed_runtime_names() -> &'static [&'static str] {
    &[
        BASE_CLASS,
        "Annotated",
        "Any",
        "BeforeValidator",
        "ClassVar",
        "ConfigDict",
        "Field",
        "ForwardRef",
        "Literal",
        "Never",
        "NotRequired",
        "Required",
        "RootModel",
        "StrEnum",
        "StrictBool",
        "StrictFloat",
        "StrictInt",
        "StrictStr",
        "TypeAlias",
        "TypedDict",
        "_purrdf_rejects",
        "_purrdf_requires",
        "_purrdf_temporal_input",
        "_purrdf_unique_items",
        "cast",
        "date",
        "datetime",
        "time",
    ]
}

fn render_schema_module(docstring: &str, defs_literal: &str) -> String {
    let mut out = String::new();
    out.push_str(&python_string(docstring));
    out.push_str("\nfrom __future__ import annotations\n\n");
    writeln!(out, "_PURRDF_DEFS = {defs_literal}")
        .expect("writing generated Python to a String cannot fail");
    finish_text(out)
}

fn render_routed_module(module: &LinkedModule) -> String {
    let mut out = String::new();
    out.push_str(&python_string(&module.docstring));
    out.push_str("\nfrom __future__ import annotations\n\n");
    out.push_str("from copy import deepcopy\n");
    out.push_str("from typing import TYPE_CHECKING\n\n");
    writeln!(
        out,
        "from {} import (",
        relative_root_import(&module.path, BASE_MODULE)
    )
    .expect("writing generated Python to a String cannot fail");
    for name in routed_runtime_names() {
        writeln!(out, "    {name},").expect("writing generated Python to a String cannot fail");
    }
    out.push_str(")\n");
    writeln!(
        out,
        "from {} import _PURRDF_DEFS\n",
        relative_root_import(&module.path, "_schema")
    )
    .expect("writing generated Python to a String cannot fail");

    if !module.dependencies.is_empty() {
        out.push_str("if TYPE_CHECKING:\n");
        for (target, symbols) in &module.dependencies {
            writeln!(
                out,
                "    from {} import (",
                relative_root_import(&module.path, target)
            )
            .expect("writing generated Python to a String cannot fail");
            for symbol in symbols {
                writeln!(out, "        {symbol},")
                    .expect("writing generated Python to a String cannot fail");
            }
            out.push_str("    )\n");
        }
        out.push('\n');
    }

    for helper in &module.helpers {
        out.push_str(&helper.source);
        out.push_str("\n\n");
    }
    for definition in module.definitions.values() {
        out.push_str(
            definition
                .source
                .as_deref()
                .expect("a complete linker plan has rendered definition source"),
        );
        out.push('\n');
    }

    let symbols = module
        .public_symbols
        .union(&module.private_symbols)
        .collect::<BTreeSet<_>>();
    out.push_str("_PURRDF_TYPES: dict[str, Any] = {\n");
    for symbol in symbols {
        writeln!(out, "    {}: {symbol},", python_string(symbol))
            .expect("writing generated Python to a String cannot fail");
    }
    out.push_str("}\n\n");
    out.push_str("__all__ = (\n");
    for symbol in &module.public_symbols {
        writeln!(out, "    {},", python_string(symbol))
            .expect("writing generated Python to a String cannot fail");
    }
    out.push_str(")\n");
    finish_text(out)
}

fn render_routed_init(docstring: &str, plan: &RoutedPackagePlan, include_version: bool) -> String {
    let mut out = String::new();
    out.push_str(&python_string(docstring));
    out.push_str("\nfrom __future__ import annotations\n\n");
    out.push_str("from typing import Any\n\n");
    out.push_str("from ._base import _PURRDF_RUNTIME_TYPES\n");
    if include_version {
        out.push_str("from .__about__ import __version__\n");
    }
    for module in plan.modules.values() {
        writeln!(out, "from .{} import (", module.path)
            .expect("writing generated Python to a String cannot fail");
        for symbol in &module.public_symbols {
            writeln!(out, "    {symbol},")
                .expect("writing generated Python to a String cannot fail");
        }
        writeln!(out, "    _PURRDF_TYPES as {},", module.namespace_alias)
            .expect("writing generated Python to a String cannot fail");
        out.push_str(")\n");
    }

    out.push_str("\n_REBUILD_NAMESPACE: dict[str, Any] = dict(_PURRDF_RUNTIME_TYPES)\n");
    out.push_str("for _namespace in (\n");
    for module in plan.modules.values() {
        writeln!(out, "    {},", module.namespace_alias)
            .expect("writing generated Python to a String cannot fail");
    }
    out.push_str("):\n");
    out.push_str("    for _name, _symbol in _namespace.items():\n");
    out.push_str("        if _name in _REBUILD_NAMESPACE:\n");
    out.push_str(
        "            raise RuntimeError(f\"duplicate generated Pydantic type symbol: {_name}\")\n",
    );
    out.push_str("        _REBUILD_NAMESPACE[_name] = _symbol\n");
    out.push_str("for _model in (\n");
    for module in plan.modules.values() {
        for symbol in &module.public_symbols {
            writeln!(out, "    {symbol},")
                .expect("writing generated Python to a String cannot fail");
        }
    }
    out.push_str("):\n");
    out.push_str("    _model.model_rebuild(force=True, _types_namespace=_REBUILD_NAMESPACE)\n\n");
    out.push_str("__all__ = (\n");
    for module in plan.modules.values() {
        for symbol in &module.public_symbols {
            writeln!(out, "    {},", python_string(symbol))
                .expect("writing generated Python to a String cannot fail");
        }
    }
    if include_version {
        out.push_str("    \"__version__\",\n");
    }
    out.push_str(")\n");
    finish_text(out)
}

fn render_init(docstring: &str, exports: &[String]) -> String {
    let mut out = String::new();
    out.push_str(&python_string(docstring));
    out.push_str("\nfrom __future__ import annotations\n\n");
    if !exports.is_empty() {
        writeln!(out, "from .{MODELS_MODULE} import (")
            .expect("writing generated Python to a String cannot fail");
        for name in exports {
            writeln!(out, "    {name},").expect("writing generated Python to a String cannot fail");
        }
        out.push_str(")\n\n");
    }
    out.push_str("__all__ = (\n");
    for name in exports {
        writeln!(out, "    {},", python_string(name))
            .expect("writing generated Python to a String cannot fail");
    }
    out.push_str(")\n");
    finish_text(out)
}

fn render_versioned_init(docstring: &str, exports: &[String]) -> String {
    let mut out = String::new();
    out.push_str(&python_string(docstring));
    out.push_str("\nfrom __future__ import annotations\n\n");
    out.push_str("from .__about__ import __version__\n\n");
    if !exports.is_empty() {
        writeln!(out, "from .{MODELS_MODULE} import (")
            .expect("writing generated Python to a String cannot fail");
        for name in exports {
            writeln!(out, "    {name},").expect("writing generated Python to a String cannot fail");
        }
        out.push_str(")\n\n");
    }
    out.push_str("__all__ = (\n");
    for name in exports {
        writeln!(out, "    {},", python_string(name))
            .expect("writing generated Python to a String cannot fail");
    }
    out.push_str("    \"__version__\",\n");
    out.push_str(")\n");
    finish_text(out)
}

fn render_about(version: &PydanticVersionStamp) -> String {
    let mut out = String::new();
    out.push_str(&python_string(version.module_docstring()));
    out.push_str("\nfrom __future__ import annotations\n\n");
    writeln!(out, "__version__ = {}", python_string(version.version()))
        .expect("writing generated Python to a String cannot fail");
    finish_text(out)
}

fn rewrite_references(
    value: &Value,
    names: &BTreeMap<String, String>,
) -> Result<Value, PydanticError> {
    let mut rewritten = value.clone();
    rewrite_in_place(&mut rewritten, names)?;
    Ok(rewritten)
}

fn rewrite_in_place(
    value: &mut Value,
    names: &BTreeMap<String, String>,
) -> Result<(), PydanticError> {
    let Value::Object(object) = value else {
        return Ok(());
    };
    if let Some(slot) = object.get_mut("$ref") {
        let reference = slot
            .as_str()
            .ok_or_else(|| PydanticError::new("JSON Schema $ref must be a string"))?;
        let def_key = reference_key(reference).ok_or_else(|| {
            PydanticError::new(format!(
                "external/non-$defs reference cannot be emitted: {reference:?}"
            ))
        })?;
        let class_name = names
            .get(&def_key)
            .ok_or_else(|| PydanticError::new(format!("dangling $defs reference {def_key:?}")))?;
        *slot = Value::String(format!("#/$defs/{class_name}"));
    }
    for keyword in schema_map_keywords() {
        if let Some(children) = object.get_mut(keyword).and_then(Value::as_object_mut) {
            for child in children.values_mut() {
                rewrite_in_place(child, names)?;
            }
        }
    }
    for keyword in schema_array_keywords() {
        if let Some(children) = object.get_mut(keyword).and_then(Value::as_array_mut) {
            for child in children {
                rewrite_in_place(child, names)?;
            }
        }
    }
    for keyword in schema_single_keywords() {
        if let Some(child) = object.get_mut(keyword) {
            rewrite_in_place(child, names)?;
        }
    }
    Ok(())
}

fn python_value(value: &Value) -> String {
    let mut out = String::new();
    push_python_value(&mut out, value);
    out
}

fn push_python_value(out: &mut String, value: &Value) {
    match value {
        Value::Null => out.push_str("None"),
        Value::Bool(true) => out.push_str("True"),
        Value::Bool(false) => out.push_str("False"),
        Value::Number(number) => write!(out, "{number}").expect("writing to a string cannot fail"),
        Value::String(text) => push_python_string(out, text),
        Value::Array(values) => {
            out.push('[');
            for (index, item) in values.iter().enumerate() {
                if index != 0 {
                    out.push_str(", ");
                }
                push_python_value(out, item);
            }
            out.push(']');
        }
        Value::Object(object) => {
            out.push('{');
            for (index, (key, item)) in object.iter().enumerate() {
                if index != 0 {
                    out.push_str(", ");
                }
                push_python_string(out, key);
                out.push_str(": ");
                push_python_value(out, item);
            }
            out.push('}');
        }
    }
}

fn python_mapping(values: &BTreeMap<String, Value>) -> String {
    format!(
        "{{{}}}",
        values
            .iter()
            .map(|(key, value)| format!("{}: {}", python_string(key), python_value(value)))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

fn python_field_name(raw: &str) -> String {
    let mut candidate = String::new();
    for ch in local_token(raw).chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            candidate.push(ch);
        } else if !candidate.ends_with('_') {
            candidate.push('_');
        }
    }
    candidate = candidate.trim_matches('_').to_owned();
    if candidate.is_empty() {
        candidate.push_str("field");
    }
    if candidate
        .chars()
        .next()
        .is_some_and(|first| first.is_ascii_digit())
    {
        candidate.insert_str(0, "field_");
    }
    if is_python_keyword(&candidate) || candidate.starts_with("model_") {
        candidate.push('_');
    }
    candidate
}

fn python_type_name(raw: &str, fallback: &str) -> String {
    let mut out = String::new();
    let mut capitalize = true;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            if capitalize && ch.is_ascii_alphabetic() {
                out.push(ch.to_ascii_uppercase());
            } else {
                out.push(ch);
            }
            capitalize = false;
        } else {
            capitalize = true;
        }
    }
    if out.is_empty() {
        out.push_str(fallback);
    }
    if out
        .chars()
        .next()
        .is_some_and(|first| first.is_ascii_digit())
    {
        out.insert(0, 'N');
    }
    if is_python_keyword(&out) {
        out.push_str("Model");
    }
    out
}

fn local_token(value: &str) -> &str {
    value
        .rsplit([':', '#', '/'])
        .next()
        .filter(|part| !part.is_empty())
        .unwrap_or(value)
}

fn join_union(types: Vec<String>) -> String {
    let mut unique = Vec::new();
    let mut seen = BTreeSet::new();
    for ty in types {
        if seen.insert(ty.clone()) {
            unique.push(ty);
        }
    }
    match unique.len() {
        0 => "Any".to_owned(),
        1 => unique.pop().expect("length checked"),
        _ => unique.join(" | "),
    }
}

fn known_schema_keyword(keyword: &str) -> bool {
    matches!(
        keyword,
        "$ref"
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
            | "additionalProperties"
            | "items"
            | "contains"
            | "minContains"
            | "maxContains"
            | "minimum"
            | "maximum"
            | "exclusiveMinimum"
            | "exclusiveMaximum"
            | "multipleOf"
            | "minLength"
            | "maxLength"
            | "pattern"
            | "minItems"
            | "maxItems"
            | "uniqueItems"
            | "format"
    )
}

fn is_annotation_keyword(keyword: &str) -> bool {
    keyword.starts_with("x-")
        || matches!(
            keyword,
            "$schema"
                | "$id"
                | "$anchor"
                | "$comment"
                | "$defs"
                | "title"
                | "description"
                | "default"
                | "examples"
                | "deprecated"
                | "readOnly"
                | "writeOnly"
        )
}

fn is_python_identifier(value: &str) -> bool {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn is_python_keyword(value: &str) -> bool {
    matches!(
        value,
        "False"
            | "None"
            | "True"
            | "and"
            | "as"
            | "assert"
            | "async"
            | "await"
            | "break"
            | "class"
            | "continue"
            | "def"
            | "del"
            | "elif"
            | "else"
            | "except"
            | "finally"
            | "for"
            | "from"
            | "global"
            | "if"
            | "import"
            | "in"
            | "is"
            | "lambda"
            | "nonlocal"
            | "not"
            | "or"
            | "pass"
            | "raise"
            | "return"
            | "try"
            | "while"
            | "with"
            | "yield"
    )
}

fn reserved_type_names() -> BTreeSet<&'static str> {
    BTreeSet::from([
        BASE_CLASS,
        "Annotated",
        "Any",
        "BeforeValidator",
        "ClassVar",
        "ConfigDict",
        "Field",
        "ForwardRef",
        "Fraction",
        "Literal",
        "Never",
        "NotRequired",
        "Required",
        "RootModel",
        "StrEnum",
        "StrictBool",
        "StrictFloat",
        "StrictInt",
        "StrictStr",
        "TypedDict",
        "date",
        "datetime",
        "time",
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json_model::json;
    use crate::json_schema::Namespaces;
    use crate::schema_import::SchemaDatatypeMap;
    use ::purrdf_rdf::loss::check_ledger_sound;

    use purrdf_xsd::datatype::XSD_NS as XSD;

    fn compiled(schema: &Value) -> CompiledSchema {
        CompiledSchema {
            schema_json: format!("{}\n", crate::json_model::write_pretty(schema)),
            openapi_json: "{}\n".to_owned(),
            losses: LossLedger::new(),
        }
    }

    fn config() -> PydanticConfig {
        PydanticConfig::new(
            "example_models",
            "Caller package documentation.",
            "Caller model documentation.",
        )
        .expect("valid config")
    }

    fn routed_config_with(
        people_module_docstring: &str,
        person_docstring: &str,
        person_digest: &str,
        version: Option<(&str, &str)>,
        swap_routes: bool,
    ) -> PydanticConfig {
        let person_module = if swap_routes {
            "vocab"
        } else {
            "domain.people"
        };
        let color_module = if swap_routes {
            "domain.people"
        } else {
            "vocab"
        };
        let topology = PydanticPackageTopology::new(
            [
                PydanticModuleConfig::new("domain.people", people_module_docstring)
                    .expect("people module"),
                PydanticModuleConfig::new("vocab", "Caller vocabulary module documentation.")
                    .expect("vocabulary module"),
            ],
            [
                PydanticClassConfig::new(
                    "Person",
                    person_module,
                    person_docstring,
                    BTreeMap::from([
                        ("definitionDigest".to_owned(), json!(person_digest)),
                        ("docs".to_owned(), json!("https://example.org/docs/person")),
                    ]),
                )
                .expect("Person route"),
                PydanticClassConfig::new(
                    "Color",
                    color_module,
                    "Caller Color documentation.",
                    BTreeMap::from([
                        ("definitionDigest".to_owned(), json!("sha256:color")),
                        ("docs".to_owned(), json!("https://example.org/docs/color")),
                    ]),
                )
                .expect("Color route"),
            ],
        )
        .expect("routed topology");
        let config = config().with_topology(topology).expect("routed config");
        if let Some((version, module_docstring)) = version {
            config
                .with_version_stamp(
                    PydanticVersionStamp::new(version, module_docstring).expect("version"),
                )
                .expect("versioned routed config")
        } else {
            config
        }
    }

    fn routed_config(include_version: bool) -> PydanticConfig {
        routed_config_with(
            "Caller people module documentation.",
            "Caller Person documentation.",
            "sha256:person",
            include_version.then_some((
                "2!3.4rc1+portable.7",
                "Caller-owned version module documentation.",
            )),
            false,
        )
    }

    fn import_config() -> SchemaImportConfig {
        let namespaces = Namespaces::new(
            "ex",
            &[("ex".to_owned(), "https://example.org/".to_owned())],
        )
        .expect("namespaces");
        let datatypes = SchemaDatatypeMap::new(
            format!("{XSD}string"),
            format!("{XSD}boolean"),
            format!("{XSD}integer"),
            format!("{XSD}decimal"),
            format!("{XSD}dateTime"),
            format!("{XSD}date"),
            format!("{XSD}time"),
            format!("{XSD}anyURI"),
        )
        .expect("datatypes");
        SchemaImportConfig::new(namespaces, datatypes)
    }

    fn compile_turtle(body: &str) -> CompiledSchema {
        let source = format!(
            r"
            @prefix ex:  <https://example.org/> .
            @prefix sh:  <http://www.w3.org/ns/shacl#> .
            @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
            {body}
            "
        );
        let dataset = crate::text_ingest::parse_turtle_to_dataset(&source, None).expect("parse");
        let shapes = crate::shapes::from_dataset(&dataset).expect("shapes");
        crate::json_schema::compile(&shapes, import_config().namespaces())
            .expect("schema compilation")
    }

    fn lossless_schema() -> Value {
        json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$defs": {
                "Color": {
                    "title": "Color",
                    "enum": ["ex:blue", "ex:red"]
                },
                "Person": {
                    "type": "object",
                    "description": "A caller-described person.",
                    "additionalProperties": false,
                    "properties": {
                        "@id": { "type": "string" },
                        "ex:active": { "type": "boolean" },
                        "ex:age": { "type": "integer", "minimum": 0 },
                        "ex:color": { "$ref": "#/$defs/Color" },
                        "ex:name": {
                            "type": "string",
                            "minLength": 1,
                            "pattern": "^[A-Z]"
                        },
                        "ex:score": { "type": "number", "maximum": 1.0 },
                        "ex:tags": {
                            "type": "array",
                            "items": { "type": "string" },
                            "minItems": 1
                        },
                        "ex:value": {
                            "anyOf": [
                                { "type": "string" },
                                { "type": "integer" }
                            ]
                        }
                    },
                    "required": ["ex:name", "ex:age"]
                }
            }
        })
    }

    #[test]
    fn config_requires_caller_identity_and_docs() {
        assert!(PydanticConfig::new("", "package", "models").is_err());
        assert!(PydanticConfig::new("bad-name", "package", "models").is_err());
        assert!(PydanticConfig::new("class", "package", "models").is_err());
        assert!(PydanticConfig::new("pkg", " ", "models").is_err());
        assert!(PydanticConfig::new("pkg", "package", "\n").is_err());
        assert!(PydanticConfig::new("org.example_models", "p", "m").is_ok());
    }

    #[test]
    fn caller_version_emits_about_and_root_export_exactly() {
        let version = PydanticVersionStamp::new(
            "2!3.4rc1+portable.7",
            "Caller-owned version module documentation.",
        )
        .expect("version");
        let config = config()
            .with_version_stamp(version)
            .expect("versioned config");
        let package = emit_pydantic(&compiled(&lossless_schema()), &config).expect("emit");

        assert_eq!(package.artifacts.len(), 5);
        let about = std::str::from_utf8(&package.artifacts["example_models/__about__.py"])
            .expect("about UTF-8");
        let init = std::str::from_utf8(&package.artifacts["example_models/__init__.py"])
            .expect("init UTF-8");
        assert!(about.starts_with("\"Caller-owned version module documentation.\"\n"));
        assert!(about.contains("__version__ = \"2!3.4rc1+portable.7\""));
        assert!(init.contains("from .__about__ import __version__"));
        assert!(init.contains("    \"__version__\","));
        assert_eq!(
            package.model_paths["Person"],
            "example_models.models.Person"
        );
        import_pydantic_package(&package, &import_config()).expect("verified import");
    }

    #[test]
    fn routed_package_owns_modules_metadata_symbols_and_version() {
        let package = emit_pydantic(&compiled(&lossless_schema()), &routed_config(true))
            .expect("emit routed package");
        assert_eq!(
            package
                .artifacts
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            [
                "example_models/__about__.py",
                "example_models/__init__.py",
                "example_models/_base.py",
                "example_models/_schema.py",
                "example_models/domain/__init__.py",
                "example_models/domain/people.py",
                "example_models/py.typed",
                "example_models/vocab.py",
            ]
        );
        assert_eq!(
            package.model_paths,
            BTreeMap::from([
                ("Color".to_owned(), "example_models.vocab.Color".to_owned(),),
                (
                    "Person".to_owned(),
                    "example_models.domain.people.Person".to_owned(),
                ),
            ])
        );

        let schema = std::str::from_utf8(&package.artifacts["example_models/_schema.py"])
            .expect("schema UTF-8");
        let people = std::str::from_utf8(&package.artifacts["example_models/domain/people.py"])
            .expect("people UTF-8");
        let vocab = std::str::from_utf8(&package.artifacts["example_models/vocab.py"])
            .expect("vocab UTF-8");
        let init = std::str::from_utf8(&package.artifacts["example_models/__init__.py"])
            .expect("init UTF-8");
        let about = std::str::from_utf8(&package.artifacts["example_models/__about__.py"])
            .expect("about UTF-8");

        assert!(schema.contains("_PURRDF_DEFS ="));
        assert!(!people.contains("_PURRDF_DEFS ="));
        assert!(!vocab.contains("_PURRDF_DEFS ="));
        assert!(people.starts_with("\"Caller people module documentation.\""));
        assert!(people.contains("    \"Caller Person documentation.\""));
        assert!(people.contains(
            "json_schema_extra={\"definitionDigest\": \"sha256:person\", \"docs\": \"https://example.org/docs/person\"}"
        ));
        assert!(people.contains("if TYPE_CHECKING:\n    from ..vocab import (\n        Color,"));
        assert!(people.contains("_PURRDF_TYPES: dict[str, Any] = {"));
        assert!(vocab.contains("class _ColorValue(StrEnum):"));
        assert!(vocab.contains("    \"Caller Color documentation.\""));
        assert!(vocab.contains("\"_ColorValue\": _ColorValue"));
        assert!(!people.contains("dict(globals())"));
        assert!(!vocab.contains("dict(globals())"));
        assert!(init.contains("from .__about__ import __version__"));
        assert!(init.contains("_model.model_rebuild("));
        assert!(about.contains("__version__ = \"2!3.4rc1+portable.7\""));
        import_pydantic_package(&package, &import_config()).expect("verified routed import");
    }

    #[test]
    fn routed_topology_requires_exact_schema_coverage() {
        let schema = compiled(&lossless_schema());
        let missing = PydanticPackageTopology::new(
            [PydanticModuleConfig::new("models", "Caller models.").expect("module")],
            [
                PydanticClassConfig::new("Person", "models", "Caller Person.", BTreeMap::new())
                    .expect("route"),
            ],
        )
        .expect("missing topology is structurally valid");
        let error = emit_pydantic(&schema, &config().with_topology(missing).expect("config"))
            .expect_err("missing route");
        assert!(error.to_string().contains("missing routes=[\"Color\"]"));

        let stale = PydanticPackageTopology::new(
            [PydanticModuleConfig::new("models", "Caller models.").expect("module")],
            [
                PydanticClassConfig::new("Color", "models", "Caller Color.", BTreeMap::new())
                    .expect("route"),
                PydanticClassConfig::new("Person", "models", "Caller Person.", BTreeMap::new())
                    .expect("route"),
                PydanticClassConfig::new("Stale", "models", "Caller stale class.", BTreeMap::new())
                    .expect("route"),
            ],
        )
        .expect("stale topology is structurally valid");
        let error = emit_pydantic(&schema, &config().with_topology(stale).expect("config"))
            .expect_err("stale route");
        assert!(error.to_string().contains("stale routes=[\"Stale\"]"));
    }

    #[test]
    fn routed_only_runtime_names_do_not_narrow_flat_compatibility() {
        let schema = compiled(&json!({ "$defs": { "TypeAlias": { "type": "string" } } }));
        emit_pydantic(&schema, &config()).expect("flat TypeAlias remains valid");
        let topology = PydanticPackageTopology::new(
            [PydanticModuleConfig::new("models", "Caller module.").expect("module")],
            [
                PydanticClassConfig::new("TypeAlias", "models", "Caller class.", BTreeMap::new())
                    .expect("route"),
            ],
        )
        .expect("topology");
        // Routed, `TypeAlias` is a runtime name, so the class takes
        // `TypeAliasModel` rather than being refused.
        let routed = emit_pydantic(&schema, &config().with_topology(topology).expect("config"))
            .expect("the routed class is renamed");
        let init =
            std::str::from_utf8(&routed.artifacts["example_models/__init__.py"]).expect("UTF-8");
        assert!(init.contains("TypeAliasModel"), "{init}");
    }

    #[test]
    fn routed_output_is_order_independent_and_helpers_stay_with_owners() {
        let schema = json!({
            "$defs": {
                "Color": { "enum": ["red", "blue"] },
                "Person": {
                    "type": "object",
                    "properties": {
                        "color": { "$ref": "#/$defs/Color" },
                        "address": {
                            "type": "object",
                            "properties": { "city": { "type": "string" } }
                        }
                    }
                }
            }
        });
        let first = emit_pydantic(&compiled(&schema), &routed_config(false)).expect("first");

        let topology = PydanticPackageTopology::new(
            [
                PydanticModuleConfig::new("vocab", "Caller vocabulary module documentation.")
                    .expect("module"),
                PydanticModuleConfig::new("domain.people", "Caller people module documentation.")
                    .expect("module"),
            ],
            [
                routed_config(false).topology().expect("topology").classes()["Color"].clone(),
                routed_config(false).topology().expect("topology").classes()["Person"].clone(),
            ],
        )
        .expect("reordered topology");
        let second = emit_pydantic(
            &compiled(&schema),
            &config().with_topology(topology).expect("config"),
        )
        .expect("second");
        assert_eq!(first, second);

        let people = std::str::from_utf8(&first.artifacts["example_models/domain/people.py"])
            .expect("people UTF-8");
        let vocab =
            std::str::from_utf8(&first.artifacts["example_models/vocab.py"]).expect("vocab UTF-8");
        assert!(people.contains("TypedDict("));
        assert!(!vocab.contains("TypedDict("));
        assert!(vocab.contains("class _ColorValue(StrEnum):"));
        assert!(!people.contains("class _ColorValue(StrEnum):"));
    }

    #[test]
    fn artifact_limits_accept_boundaries_and_reject_each_one_over() {
        let limits = ArtifactLimits {
            artifact_bytes: 4,
            output_bytes: 6,
            artifacts: 2,
        };
        let mut accepted = ArtifactAccumulator::with_limits(limits);
        accepted
            .insert("a.py".to_owned(), vec![0; 4])
            .expect("artifact boundary");
        accepted
            .insert("b.py".to_owned(), vec![0; 2])
            .expect("output boundary");
        assert!(accepted.insert("c.py".to_owned(), Vec::new()).is_err());

        let mut artifact_over = ArtifactAccumulator::with_limits(limits);
        assert!(artifact_over.insert("a.py".to_owned(), vec![0; 5]).is_err());

        let mut output_over = ArtifactAccumulator::with_limits(limits);
        output_over
            .insert("a.py".to_owned(), vec![0; 4])
            .expect("first artifact");
        let error = output_over
            .insert("b.py".to_owned(), vec![0; 3])
            .expect_err("combined output exceeds six bytes");
        let fields = purrdf_testkit::error_capture::Capture::read(&error).child("cause");
        assert!(matches!(
            fields.field("path"),
            purrdf_hash::error::ErrorValue::Text("b.py")
        ));
        for (field, expected) in [("current", 4), ("attempted", 3), ("total", 7), ("limit", 6)] {
            assert!(
                matches!(fields.field(field),purrdf_hash::error::ErrorValue::ByteCount(value) if value==expected)
            );
        }
        assert!(matches!(
            output_over.insert("a.py".into(), Vec::new()),
            Err(PydanticError::Emission(
                crate::SchemaEmissionError::Duplicate { .. }
            ))
        ));
        output_over
            .insert("b.py".into(), vec![0; 2])
            .expect("failed inserts consume no capacity");
    }

    #[test]
    fn emits_deterministic_lossless_package() {
        let compiled = compiled(&lossless_schema());
        let first = emit_pydantic(&compiled, &config()).expect("emit");
        let second = emit_pydantic(&compiled, &config()).expect("emit again");
        assert_eq!(first, second);
        assert!(first.losses.is_empty(), "{}", first.losses.render_json());
        assert_eq!(
            first.model_paths.get("Person").map(String::as_str),
            Some("example_models.models.Person")
        );
        assert_eq!(first.artifacts.len(), 4);
        assert!(first.artifacts.contains_key("example_models/__init__.py"));
        assert!(first.artifacts.contains_key("example_models/_base.py"));
        assert!(first.artifacts.contains_key("example_models/models.py"));
        assert!(first.artifacts.contains_key("example_models/py.typed"));

        let models = std::str::from_utf8(&first.artifacts["example_models/models.py"])
            .expect("generated Python is UTF-8");
        let base = std::str::from_utf8(&first.artifacts["example_models/_base.py"])
            .expect("generated Python is UTF-8");
        assert!(models.contains("class Color(RootModel["));
        assert!(models.contains("class _ColorValue(StrEnum):"));
        assert!(models.contains("class Person(PurrdfBaseModel):"));
        assert!(models.contains("extra=\"forbid\""));
        assert!(models.contains("age: Annotated[StrictInt, Field(ge=0)]"));
        assert!(models.contains("Field(alias=\"ex:age\")"));
        assert!(models.contains("default=None, alias=\"@id\""));
        assert!(models.contains("\"$ref\": \"#/$defs/Color\""));
        assert!(!models.contains("super().model_json_schema"));
        assert!(base.contains("populate_by_name=False"));
        assert!(!base.contains("populate_by_name=True"));
        assert!(!models.contains("blackcatinformatics.ca"));
        assert!(!models.contains("gmeow"));
    }

    #[test]
    fn emitted_package_imports_byte_exactly_and_corruption_fails_closed() {
        let compiled = compile_turtle(
            r#"
            ex:PersonShape a sh:NodeShape ;
                sh:targetClass ex:Person ;
                sh:closed true ;
                sh:property [
                    sh:path ex:name ;
                    sh:datatype xsd:string ;
                    sh:minCount 1 ;
                    sh:maxCount 1 ;
                    sh:pattern "^[A-Z]"
                ] ;
                sh:property [
                    sh:path ex:friend ;
                    sh:class ex:Person ;
                    sh:maxCount 1
                ] ;
                sh:property [
                    sh:path ex:state ;
                    sh:maxCount 1 ;
                    sh:in ( ex:active "inactive" )
                ] .
            "#,
        );
        let package = emit_pydantic(&compiled, &config()).expect("emit");
        assert_eq!(package.source_schema_json(), compiled.schema_json);
        let imported = import_pydantic_package(&package, &import_config()).expect("import");
        assert!(
            imported.losses.is_empty(),
            "{}",
            imported.losses.render_json()
        );
        let recompiled =
            crate::json_schema::compile(&imported.shapes, import_config().namespaces())
                .expect("schema compilation");
        assert_eq!(recompiled.schema_json, compiled.schema_json);

        let repeated = import_pydantic_package(&package, &import_config()).expect("repeat");
        let repeated = crate::json_schema::compile(&repeated.shapes, import_config().namespaces())
            .expect("schema compilation");
        assert_eq!(repeated.schema_json, recompiled.schema_json);

        let mut bad = package.clone();
        bad.dialect = "pydantic-v3".to_owned();
        assert!(import_pydantic_package(&bad, &import_config()).is_err());

        let mut bad = package.clone();
        bad.artifacts
            .values_mut()
            .next()
            .expect("artifact")
            .extend_from_slice(b"# drift\n");
        assert!(import_pydantic_package(&bad, &import_config()).is_err());

        let mut bad = package;
        *bad.model_paths.values_mut().next().expect("model path") =
            "oracle_models.models.Missing".to_owned();
        assert!(import_pydantic_package(&bad, &import_config()).is_err());
    }

    #[test]
    fn retained_source_and_emission_configuration_tampering_fail_closed() {
        let package =
            emit_pydantic(&compiled(&lossless_schema()), &routed_config(true)).expect("emit");

        let mut bad_source = package.clone();
        bad_source.source_schema_json = format!("{}\n", bad_source.source_schema_json).into();
        let error = import_pydantic_package(&bad_source, &import_config())
            .expect_err("retained source mutation");
        assert!(error.to_string().contains("emission fingerprint"));

        let topology = routed_config(true)
            .topology()
            .expect("routed topology")
            .clone();
        let version = routed_config(true)
            .version_stamp()
            .expect("version stamp")
            .clone();
        let changed_base_configs = [
            PydanticConfig::new(
                "changed_models",
                "Caller package documentation.",
                "Caller model documentation.",
            )
            .expect("changed package name"),
            PydanticConfig::new(
                "example_models",
                "Changed package documentation.",
                "Caller model documentation.",
            )
            .expect("changed package docstring"),
            PydanticConfig::new(
                "example_models",
                "Caller package documentation.",
                "Changed support documentation.",
            )
            .expect("changed models docstring"),
        ]
        .into_iter()
        .map(|config| {
            config
                .with_topology(topology.clone())
                .expect("same topology")
                .with_version_stamp(version.clone())
                .expect("same version")
        });
        let changed_routed_configs = [
            routed_config_with(
                "Changed people module documentation.",
                "Caller Person documentation.",
                "sha256:person",
                Some((
                    "2!3.4rc1+portable.7",
                    "Caller-owned version module documentation.",
                )),
                false,
            ),
            routed_config_with(
                "Caller people module documentation.",
                "Changed Person documentation.",
                "sha256:person",
                Some((
                    "2!3.4rc1+portable.7",
                    "Caller-owned version module documentation.",
                )),
                false,
            ),
            routed_config_with(
                "Caller people module documentation.",
                "Caller Person documentation.",
                "sha256:changed",
                Some((
                    "2!3.4rc1+portable.7",
                    "Caller-owned version module documentation.",
                )),
                false,
            ),
            routed_config_with(
                "Caller people module documentation.",
                "Caller Person documentation.",
                "sha256:person",
                Some((
                    "2!3.4rc2+portable.7",
                    "Caller-owned version module documentation.",
                )),
                false,
            ),
            routed_config_with(
                "Caller people module documentation.",
                "Caller Person documentation.",
                "sha256:person",
                Some(("2!3.4rc1+portable.7", "Changed version documentation.")),
                false,
            ),
            routed_config_with(
                "Caller people module documentation.",
                "Caller Person documentation.",
                "sha256:person",
                Some((
                    "2!3.4rc1+portable.7",
                    "Caller-owned version module documentation.",
                )),
                true,
            ),
        ];
        for changed in changed_base_configs.chain(changed_routed_configs) {
            let mut bad = package.clone();
            bad.config = changed;
            assert!(
                import_pydantic_package(&bad, &import_config()).is_err(),
                "changed retained configuration must fail closed"
            );
        }
    }

    #[test]
    fn verified_package_imports_recursive_nullable_and_finite_schema() {
        let schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$defs": {
                "Choice": { "enum": ["ex:open", "ex:closed"] },
                "Person": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "ex:choice": { "$ref": "#/$defs/Choice" },
                        "ex:friend": { "$ref": "#/$defs/Person" },
                        "ex:maybe": { "type": ["string", "null"] }
                    }
                }
            }
        });
        let package = emit_pydantic(&compiled(&schema), &config()).expect("emit");
        let imported = import_pydantic_package(&package, &import_config()).expect("import");
        check_ledger_sound(&imported.losses, PYDANTIC_DIALECT, "shacl")
            .expect("sound reverse ledger");
        assert_eq!(imported.shapes.node_shapes.len(), 1);
        assert!(
            imported
                .losses
                .entries()
                .iter()
                .all(|entry| { matches!(&entry.subject, purrdf_core::LossSubject::Pointer(_)) })
        );
    }

    #[test]
    fn a_million_node_annotation_is_read_in_linear_work_not_refused() {
        let schema = json!({
            "$defs": {
                "ResourceHolder": {
                    "type": "object",
                    "x-resource-probe": vec![Value::Null; 1_000_000]
                }
            }
        });
        let compiled = CompiledSchema {
            schema_json: crate::json_model::write_compact(&schema),
            openapi_json: "{}\n".to_owned(),
            losses: LossLedger::new(),
        };

        // A million-node annotation is bounded by its own size, not refused:
        // every surface reads it in linear work.
        emit_pydantic(&compiled, &config()).expect("Pydantic emits the annotation");

        let typescript_config = crate::typescript::TypeScriptConfig::new(
            "@example/resource-probe",
            "Caller package.",
            "Caller module.",
        )
        .expect("TypeScript config");
        let package = crate::typescript::emit_typescript(&compiled, &typescript_config)
            .expect("TypeScript emits annotation");
        crate::typescript::import_typescript_package(&package, &import_config())
            .expect("TypeScript reads the annotation back");
        drop(package);

        let graphql_config = crate::graphql::GraphqlConfig::new(
            "ResourceProbe",
            "Caller package.",
            "Caller module.",
            "JsonCarrier",
        )
        .expect("GraphQL config");
        let package = crate::graphql::emit_graphql(&compiled, &graphql_config)
            .expect("GraphQL emits annotation");
        crate::graphql::import_graphql_package(&package, &import_config())
            .expect("GraphQL reads the annotation back");
    }

    #[test]
    fn caller_docstrings_are_the_only_module_prose() {
        let out = emit_pydantic(&compiled(&lossless_schema()), &config()).expect("emit");
        let init = std::str::from_utf8(&out.artifacts["example_models/__init__.py"]).unwrap();
        let models = std::str::from_utf8(&out.artifacts["example_models/models.py"]).unwrap();
        assert!(init.starts_with("\"Caller package documentation.\""));
        assert!(models.starts_with("\"Caller model documentation.\""));
    }

    #[test]
    fn union_types_distribute_constraints_to_matching_branches() {
        let schema = json!({
            "$defs": {
                "Holder": {
                    "type": "object",
                    "properties": {
                        "ex:choice": {
                            "anyOf": [
                                { "type": ["string", "null"] },
                                { "type": "integer" }
                            ],
                            "minLength": 2
                        },
                        "ex:count": {
                            "type": ["integer", "null"],
                            "minimum": 0
                        },
                        "ex:label": {
                            "type": ["string", "null"],
                            "minLength": 2,
                            "pattern": "^[A-Z]"
                        },
                        "ex:score": {
                            "type": ["number", "null"],
                            "maximum": 1
                        },
                        "ex:tags": {
                            "type": ["array", "null"],
                            "items": { "type": "string" },
                            "minItems": 1
                        }
                    }
                }
            }
        });
        let out = emit_pydantic(&compiled(&schema), &config()).expect("emit");
        assert!(out.losses.is_empty(), "{}", out.losses.render_json());
        let models = std::str::from_utf8(&out.artifacts["example_models/models.py"]).unwrap();
        assert!(
            models.contains("choice: Annotated[StrictStr, Field(min_length=2)] | None | StrictInt")
        );
        assert!(models.contains("count: Annotated[StrictInt, Field(ge=0)] | None"));
        assert!(models.contains(
            "label: Annotated[StrictStr, Field(min_length=2, pattern=\"^[A-Z]\")] | None"
        ));
        assert!(models.contains(
            "score: Annotated[Annotated[StrictFloat, Field(allow_inf_nan=False)] | StrictInt, \
             Field(le=1)] | None"
        ));
        assert!(models.contains("tags: Annotated[list[StrictStr], Field(min_length=1)] | None"));
    }

    #[test]
    fn consumes_the_public_shacl_compiler_surface() {
        let turtle = r"
            @prefix ex:  <https://example.org/> .
            @prefix sh:  <http://www.w3.org/ns/shacl#> .
            @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .

            ex:PersonShape a sh:NodeShape ;
                sh:targetClass ex:Person ;
                sh:closed true ;
                sh:property [
                    sh:path ex:name ;
                    sh:datatype xsd:string ;
                    sh:minCount 1 ;
                    sh:maxCount 1 ;
                    sh:minLength 1
                ] .
        ";
        let dataset =
            crate::text_ingest::parse_turtle_to_dataset(turtle, None).expect("parse SHACL");
        let shapes = crate::shapes::from_dataset(&dataset).expect("type SHACL");
        let namespaces = Namespaces::new(
            "ex",
            &[("ex".to_owned(), "https://example.org/".to_owned())],
        )
        .expect("caller namespace");
        let compiled =
            crate::json_schema::compile(&shapes, &namespaces).expect("schema compilation");
        let out = emit_pydantic(&compiled, &config()).expect("emit compiled schema");

        assert!(out.model_paths.contains_key("Person"));
        assert!(out.model_paths.contains_key("Node"));
        assert!(out.model_paths.contains_key("Annotation"));
        check_ledger_sound(&out.losses, "json-schema", "pydantic-v2")
            .expect("compiler-produced losses stay profile-sound");
        let models = std::str::from_utf8(&out.artifacts["example_models/models.py"]).unwrap();
        assert!(models.contains("class Person(PurrdfBaseModel):"));
        assert!(
            models.contains("name: Annotated[StrictStr, Field(min_length=1)] ="),
            "{models}"
        );
        assert!(models.contains(" = Field(alias=\"ex:name\")"));
    }

    #[test]
    fn object_enum_members_remain_object_carriers() {
        let schema = json!({
            "$defs": {
                "State": {
                    "enum": [
                        { "@id": "ex:open" },
                        { "@id": "ex:closed" }
                    ]
                },
                "Holder": {
                    "type": "object",
                    "properties": {
                        "ex:state": { "$ref": "#/$defs/State" }
                    },
                    "required": ["ex:state"]
                }
            }
        });
        let out = emit_pydantic(&compiled(&schema), &config()).expect("emit");
        let models = std::str::from_utf8(&out.artifacts["example_models/models.py"]).unwrap();
        assert!(models.contains("TypedDict("));
        assert!(models.contains("\"@id\": Required[ForwardRef(\"Literal[\\\"ex:open\\\"]\")"));
        assert!(out.losses.is_empty(), "{}", out.losses.render_json());
    }

    /// A `not` whose schema the runtime check evaluates is enforced by a
    /// before-validator over the raw JSON input, `$ref`s rewritten to the
    /// package's `$defs` keys; one outside the table stays a recorded loss.
    #[test]
    fn evaluable_negation_is_enforced_at_runtime() {
        let schema = json!({
            "$defs": {
                "Holder": {
                    "type": "object",
                    "properties": {
                        "ex:typed": {
                            "not": {
                                "anyOf": [
                                    { "$ref": "#/$defs/Reserved" },
                                    {
                                        "type": "object",
                                        "properties": {
                                            "@type": { "const": "xsd:date" },
                                            "@value": {
                                                "type": "string",
                                                "not": { "pattern": "^2020-" }
                                            }
                                        },
                                        "required": ["@value", "@type"]
                                    }
                                ]
                            }
                        },
                        "ex:keys": { "not": { "propertyNames": { "maxLength": 1 } } }
                    }
                },
                "Reserved": { "enum": ["reserved"] }
            }
        });
        let out = emit_pydantic(&compiled(&schema), &config()).expect("emit");
        let models = std::str::from_utf8(&out.artifacts["example_models/models.py"]).unwrap();
        assert!(models.contains("def _purrdf_rejects(schema: Any, defs: Any)"));
        assert!(
            models.contains(
                "BeforeValidator(_purrdf_rejects({\"anyOf\": [{\"$ref\": \"#/$defs/Reserved\"}"
            ),
            "{models}"
        );
        let located = out
            .losses
            .entries()
            .iter()
            .filter(|entry| entry.code.as_ref() == "negation-validation-dropped")
            .map(|entry| entry.subject.clone())
            .collect::<Vec<_>>();
        assert_eq!(
            located,
            [crate::schema_catalog::pointer_subject(
                "#/$defs/Holder/properties/ex:keys/not"
            )]
        );
    }

    #[test]
    fn enforces_every_composition_the_runtime_check_evaluates() {
        let schema = json!({
            "$defs": {
                "Held": {
                    "type": "object",
                    "properties": {
                        "ex:contains": {
                            "type": "array",
                            "items": { "type": "integer" },
                            "contains": { "const": 1 }
                        },
                        "ex:intersection": {
                            "allOf": [{ "type": "integer" }, { "type": "integer", "minimum": 1 }]
                        },
                        "ex:one": {
                            "oneOf": [{ "type": "integer" }, { "enum": [1, "a"] }]
                        }
                    }
                }
            }
        });
        let out = emit_pydantic(&compiled(&schema), &config()).expect("emit");
        assert!(
            out.losses.entries().is_empty(),
            "{}",
            out.losses.render_json()
        );
        let models = String::from_utf8(out.artifacts["example_models/models.py"].clone())
            .expect("UTF-8 models");
        for required in [
            r#"BeforeValidator(_purrdf_requires({"contains": {"const": 1}}, _PURRDF_DEFS))"#,
            r#"BeforeValidator(_purrdf_requires({"allOf": [{"type": "integer"}, {"minimum": 1, "type": "integer"}]}, _PURRDF_DEFS))"#,
            r#"BeforeValidator(_purrdf_requires({"oneOf": [{"type": "integer"}, {"enum": [1, "a"]}]}, _PURRDF_DEFS))"#,
        ] {
            assert!(
                models.contains(required),
                "{required} missing from:\n{models}"
            );
        }
        assert!(models.contains("def _purrdf_requires(schema: Any, defs: Any)"));
    }

    #[test]
    fn records_every_unprojectable_runtime_construct_soundly() {
        let schema = json!({
            "$defs": {
                "Lossy": {
                    "type": "object",
                    "properties": {
                        "ex:conditional": {
                            "if": { "type": "string" },
                            "then": { "minLength": 2 }
                        },
                        "ex:contains": {
                            "type": "array",
                            "items": { "type": "integer" },
                            "contains": { "propertyNames": { "maxLength": 1 } },
                            "minContains": 2
                        },
                        "ex:conjoined": {
                            "type": "string",
                            "anyOf": [{ "const": "a" }, { "const": "b" }]
                        },
                        "ex:format": { "type": "string", "format": "email" },
                        "ex:intersection": {
                            "allOf": [{ "type": "integer" }, { "propertyNames": { "maxLength": 1 } }]
                        },
                        "ex:negated": { "not": { "propertyNames": { "maxLength": 1 } } },
                        "ex:odd": { "uniqueItems": true, "type": "array" },
                        "ex:one": {
                            "oneOf": [{ "type": "integer" }, { "propertyNames": { "maxLength": 1 } }]
                        },
                        "ex:temporal": {
                            "type": "string",
                            "format": "date-time",
                            "minLength": 20
                        }
                    }
                }
            }
        });
        let out = emit_pydantic(&compiled(&schema), &config()).expect("emit");
        let codes: BTreeSet<&str> = out
            .losses
            .entries()
            .iter()
            .map(|entry| entry.code.as_ref())
            .collect();
        assert_eq!(
            codes,
            BTreeSet::from([
                "array-contains-validation-dropped",
                "conditional-validation-dropped",
                "format-validation-widened",
                "intersection-validation-widened",
                "keyword-validation-dropped",
                "negation-validation-dropped",
                "one-of-validation-widened",
            ])
        );
        check_ledger_sound(&out.losses, "json-schema", "pydantic-v2")
            .expect("every runtime code is in the closed profile");
        assert_eq!(
            out.losses
                .entries()
                .iter()
                .filter(|entry| entry.code.as_ref() == "intersection-validation-widened")
                .count(),
            2,
            "both allOf and anyOf-with-siblings are ledgered as intersections"
        );
        assert!(out.losses.entries().iter().any(|entry| {
            entry.code.as_ref() == "keyword-validation-dropped"
                && entry.subject
                    == crate::schema_catalog::pointer_subject(
                        "#/$defs/Lossy/properties/ex:temporal/minLength",
                    )
        }));
        assert!(out.losses.entries().iter().any(|entry| {
            entry.code.as_ref() == "format-validation-widened"
                && entry.subject
                    == crate::schema_catalog::pointer_subject(
                        "#/$defs/Lossy/properties/ex:temporal/format",
                    )
        }));
        assert!(
            out.losses
                .entries()
                .iter()
                .all(|entry| entry.subject != purrdf_core::LossSubject::Absent)
        );
    }

    #[test]
    fn refuses_semantic_pattern_mismatches_in_every_schema_position() {
        for pattern in [r"\d", r"\s", r"\w", ".", r"(?=a)", r"\p{L}"] {
            let constraint = json!({"type": "string", "pattern": pattern});
            let mut variants = vec![constraint.clone()];
            for key in ["allOf", "anyOf", "oneOf", "prefixItems"] {
                variants.push(json!({key: [constraint.clone()]}));
            }
            for key in [
                "items",
                "not",
                "if",
                "then",
                "else",
                "contains",
                "propertyNames",
                "additionalProperties",
                "unevaluatedProperties",
                "unevaluatedItems",
                "additionalItems",
                "contentSchema",
            ] {
                variants.push(json!({key: constraint.clone()}));
            }
            for key in [
                "properties",
                "patternProperties",
                "dependentSchemas",
                "$defs",
            ] {
                variants.push(json!({key: {"nested": constraint.clone()}}));
            }
            for definition in variants {
                let schema = json!({"$defs": {"Probe": definition}});
                let error = emit_pydantic(&compiled(&schema), &config())
                    .expect_err("unsafe pattern must refuse");
                assert!(error.to_string().contains("pattern"), "{error}");
            }
        }
    }

    #[test]
    fn refuses_non_string_pattern_metadata() {
        let schema = json!({"$defs": {"Probe": {"type": "string", "pattern": 42}}});
        let error =
            emit_pydantic(&compiled(&schema), &config()).expect_err("pattern must be typed");
        assert!(error.to_string().contains("pattern must be a string"));
    }

    #[test]
    fn hard_fails_dangling_external_and_malformed_references() {
        for reference in ["#/$defs/Missing", "https://example.org/schema"] {
            let schema = json!({
                "$defs": {
                    "Holder": {
                        "type": "object",
                        "properties": { "ex:value": { "$ref": reference } }
                    }
                }
            });
            assert!(emit_pydantic(&compiled(&schema), &config()).is_err());
        }
        let schema = json!({
            "$defs": {
                "Holder": {
                    "type": "object",
                    "properties": { "ex:value": { "$ref": 7 } }
                }
            }
        });
        assert!(emit_pydantic(&compiled(&schema), &config()).is_err());

        for keyword in ["$dynamicRef", "$recursiveRef"] {
            let schema = json!({
                "$defs": {
                    "Holder": {
                        "type": "object",
                        "properties": {
                            "ex:value": { keyword: "#/$defs/Holder" }
                        }
                    }
                }
            });
            assert!(emit_pydantic(&compiled(&schema), &config()).is_err());
        }
    }

    #[test]
    fn hard_fails_name_collisions_and_required_drift() {
        let collision = json!({
            "$defs": {
                "a-b": { "type": "string" },
                "a_b": { "type": "string" }
            }
        });
        // Keys whose class names collide take `<Name>Model` in key order.
        let renamed = emit_pydantic(&compiled(&collision), &config()).expect("renamed classes");
        let models =
            std::str::from_utf8(&renamed.artifacts["example_models/models.py"]).expect("UTF-8");
        assert!(models.contains("class ABModel("), "{models}");

        let field_collision = json!({
            "$defs": {
                "Holder": {
                    "type": "object",
                    "properties": {
                        "a:value": { "type": "string" },
                        "b:value": { "type": "string" }
                    }
                }
            }
        });
        // Properties whose field names collide take `value_2`, keeping their
        // property names as aliases.
        let renamed =
            emit_pydantic(&compiled(&field_collision), &config()).expect("renamed fields");
        let models =
            std::str::from_utf8(&renamed.artifacts["example_models/models.py"]).expect("UTF-8");
        assert!(models.contains("value_2:"), "{models}");
        assert!(models.contains("alias=\"b:value\""), "{models}");

        let required = json!({
            "$defs": {
                "Holder": {
                    "type": "object",
                    "properties": { "ex:value": { "type": "string" } },
                    "required": ["ex:missing"]
                }
            }
        });
        assert!(emit_pydantic(&compiled(&required), &config()).is_err());
    }

    #[test]
    fn escaped_json_pointer_definition_keys_are_reversible() {
        let schema = json!({
            "$defs": {
                "path/with~token": { "type": "string" },
                "Holder": {
                    "type": "object",
                    "properties": {
                        "ex:value": { "$ref": "#/$defs/path~1with~0token" }
                    }
                }
            }
        });
        let out = emit_pydantic(&compiled(&schema), &config()).expect("emit");
        assert_eq!(
            out.model_paths.get("path/with~token").map(String::as_str),
            Some("example_models.models.PathWithToken")
        );
        let models = std::str::from_utf8(&out.artifacts["example_models/models.py"]).unwrap();
        assert!(models.contains("#/$defs/PathWithToken"));
        assert!(models.contains("\"PathWithToken\": {\"type\": \"string\"}"));
        assert!(!models.contains("\"path/with~token\": {\"type\": \"string\"}"));
    }

    #[test]
    fn ref_named_properties_and_enum_data_are_not_schema_references() {
        let schema = json!({
            "$defs": {
                "Target": { "type": "string" },
                "Holder": {
                    "type": "object",
                    "properties": {
                        "$ref": { "type": "string" },
                        "ex:choice": { "enum": [{ "$ref": "literal-data" }] },
                        "ex:target": { "$ref": "#/$defs/Target" }
                    }
                }
            }
        });
        let out = emit_pydantic(&compiled(&schema), &config()).expect("emit");
        let models = std::str::from_utf8(&out.artifacts["example_models/models.py"]).unwrap();
        assert!(models.contains("\"enum\": [{\"$ref\": \"literal-data\"}]"));
        assert!(models.contains("\"ex:target\": {\"$ref\": \"#/$defs/Target\"}"));
        assert!(models.contains("ref: StrictStr = Field(default=None, alias=\"$ref\")"));
    }
}
