// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Deterministic JSON-LD 1.1 context compilation and offline resolution.
//!
//! The types in this module form the semantic seam shared by JSON-LD and YAML-LD.
//! Context documents are caller-owned, decoded without duplicate members, resolved only
//! through an immutable local registry, and compiled into one active/inverse context.
//! No code in this module performs network I/O or supplies a vocabulary default.

mod compiler;
mod selection;
pub(in crate::native_codecs::jsonld) use compiler::is_control;
mod options;
mod strict;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use purrdf_lex::json::Value;

use super::{ByteLimit, MAX_JSON_LD_DOCUMENT_BYTES};
use crate::RdfDiagnostic;

pub use options::{JsonLdSerializeMode, JsonLdSerializeOptions};

use self::strict::{StrictJsonLimits, parse_strict_json};

/// Version of the closed JSON-LD serialization-options document.
pub const JSON_LD_SERIALIZE_OPTIONS_VERSION: u32 = 1;

const DEFAULT_MAX_CONTEXT_BYTES: usize = 1_048_576;
const DEFAULT_MAX_REGISTRY_DOCUMENTS: usize = 128;
const DEFAULT_MAX_REGISTRY_BYTES: usize = 8_388_608;
const DEFAULT_MAX_TERMS: usize = 4_096;
const DEFAULT_MAX_NESTING: usize = 64;
const DEFAULT_MAX_EXPANSION_WORK: usize = 262_144;
const DEFAULT_MAX_DEFINITION_COMPLEXITY: usize = 131_072;
const MAX_JSON_LD_DOCUMENT_DEPTH: usize = 128;
// Raised to 2^25 in lock-step with `MAX_JSON_LD_CARRIER_ROWS`: a large whole-ontology
// document expands to tens of millions of values, still inside the memory-safe decode envelope.
const MAX_JSON_LD_DOCUMENT_VALUES: usize = 33_554_432;

/// The resource bounds of one JSON-LD source document read.
///
/// A document read refuses a repeated member name under every bound
/// (RFC 7493 section 2.3); these limits only narrow how large and how deep a document may
/// be: a field above [`Self::DEFAULT`] is clamped to it, so no caller exceeds the fixed envelope. A hosted input selects them
/// through a secure profile; every other read uses [`Self::DEFAULT`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JsonLdDocumentLimits {
    /// The most document bytes, counted logically on every target.
    pub max_bytes: u64,
    /// The most arrays and objects open at once; never more than 128.
    pub max_depth: usize,
    /// The most value occurrences.
    pub max_values: usize,
    /// The most bytes one decoded string or member name may hold.
    pub max_string_bytes: usize,
}

impl JsonLdDocumentLimits {
    /// 4 GiB of document, depth 128, 2^25 values and no string bound beyond the document.
    pub const DEFAULT: Self = Self {
        max_bytes: MAX_JSON_LD_DOCUMENT_BYTES.bytes(),
        max_depth: MAX_JSON_LD_DOCUMENT_DEPTH,
        max_values: MAX_JSON_LD_DOCUMENT_VALUES,
        max_string_bytes: usize::MAX,
    };
}

impl JsonLdDocumentLimits {
    /// Every field at most its [`Self::DEFAULT`] value, so a caller can only narrow.
    pub(super) fn clamped(self) -> Self {
        let ceiling = Self::DEFAULT;
        Self {
            max_bytes: self.max_bytes.min(ceiling.max_bytes),
            max_depth: self.max_depth.min(ceiling.max_depth),
            max_values: self.max_values.min(ceiling.max_values),
            max_string_bytes: self.max_string_bytes.min(ceiling.max_string_bytes),
        }
    }
}

impl Default for JsonLdDocumentLimits {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Fixed resource ceilings for context decoding and compilation.
///
/// Public compilation always uses [`Default`]. The fields are intentionally private:
/// every PurRDF consumer receives the same denial-of-service and portability envelope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JsonLdContextLimits {
    context_bytes: usize,
    registry_documents: usize,
    registry_bytes: usize,
    terms: usize,
    nesting: usize,
    expansion_work: usize,
    definition_complexity: usize,
}

impl JsonLdContextLimits {
    /// The fixed resource envelope shared by all public context compilation.
    pub const DEFAULT: Self = Self {
        context_bytes: DEFAULT_MAX_CONTEXT_BYTES,
        registry_documents: DEFAULT_MAX_REGISTRY_DOCUMENTS,
        registry_bytes: DEFAULT_MAX_REGISTRY_BYTES,
        terms: DEFAULT_MAX_TERMS,
        nesting: DEFAULT_MAX_NESTING,
        expansion_work: DEFAULT_MAX_EXPANSION_WORK,
        definition_complexity: DEFAULT_MAX_DEFINITION_COMPLEXITY,
    };

    /// Maximum UTF-8 bytes in one supplied context or registry document.
    pub const fn max_context_bytes(self) -> usize {
        self.context_bytes
    }

    /// Maximum number of documents in an offline registry.
    pub const fn max_registry_documents(self) -> usize {
        self.registry_documents
    }

    /// Maximum aggregate bytes retained by an offline registry.
    pub const fn max_registry_bytes(self) -> usize {
        self.registry_bytes
    }

    /// Maximum UTF-8 bytes accepted by shared context-bearing options documents.
    ///
    /// The envelope may contain one local context, the full aggregate offline
    /// registry, and bounded registry keys/JSON structure.
    pub const fn max_options_bytes(self) -> usize {
        self.context_bytes
            .saturating_add(self.registry_bytes)
            .saturating_add(self.context_bytes)
    }

    /// Maximum compiled term definitions across one compilation.
    pub const fn max_terms(self) -> usize {
        self.terms
    }

    /// Maximum JSON/context recursion depth.
    pub const fn max_nesting(self) -> usize {
        self.nesting
    }

    /// Maximum bounded context-processing operations.
    pub const fn max_expansion_work(self) -> usize {
        self.expansion_work
    }

    /// Maximum aggregate definition keys and scalar bytes processed.
    pub const fn max_definition_complexity(self) -> usize {
        self.definition_complexity
    }

    fn strict_json(self) -> StrictJsonLimits {
        StrictJsonLimits {
            bytes: ByteLimit::from_usize(self.context_bytes),
            depth: self.nesting,
            values: self.expansion_work,
            string_bytes: usize::MAX,
        }
    }

    fn strict_options_json(self) -> StrictJsonLimits {
        StrictJsonLimits {
            bytes: ByteLimit::from_usize(self.max_options_bytes()),
            depth: self.nesting,
            values: self.expansion_work,
            string_bytes: usize::MAX,
        }
    }
}

impl Default for JsonLdContextLimits {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Base direction carried by a JSON-LD 1.1 context or term definition: the one
/// RDF 1.2 base-direction enum, whose `as_str` is the JSON-LD `@direction` spelling.
pub use purrdf_core::RdfTextDirection as JsonLdDirection;

/// Explicit nullable mapping in a JSON-LD term definition.
///
/// The surrounding `Option` used by term getters distinguishes an absent mapping from
/// either of these explicit states.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum JsonLdNullable<T> {
    /// The context explicitly resets the inherited value with JSON `null`.
    Null,
    /// The context supplies a concrete value.
    Value(T),
}

impl<T> JsonLdNullable<T> {
    /// Borrow the concrete value while preserving the explicit-null state.
    pub const fn as_ref(&self) -> JsonLdNullable<&T> {
        match self {
            Self::Null => JsonLdNullable::Null,
            Self::Value(value) => JsonLdNullable::Value(value),
        }
    }
}

/// One JSON-LD 1.1 container mapping component.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum JsonLdContainer {
    /// Preserve a set even when it contains one value.
    Set,
    /// Compact an RDF collection through a list object.
    List,
    /// Index values by language.
    Language,
    /// Index values by `@index` or a mapped index property.
    Index,
    /// Index node objects by `@id`.
    Id,
    /// Index node objects by `@type`.
    Type,
    /// Compact named graph objects.
    Graph,
}

impl JsonLdContainer {
    /// JSON-LD keyword spelling of this container component.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Set => "@set",
            Self::List => "@list",
            Self::Language => "@language",
            Self::Index => "@index",
            Self::Id => "@id",
            Self::Type => "@type",
            Self::Graph => "@graph",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "@set" => Some(Self::Set),
            "@list" => Some(Self::List),
            "@language" => Some(Self::Language),
            "@index" => Some(Self::Index),
            "@id" => Some(Self::Id),
            "@type" => Some(Self::Type),
            "@graph" => Some(Self::Graph),
            _ => None,
        }
    }
}

/// Type coercion attached to a compiled JSON-LD term.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum JsonLdTypeMapping {
    /// Coerce strings to node identifiers resolved document-relatively.
    Id,
    /// Coerce strings to node identifiers resolved against `@vocab`.
    Vocab,
    /// Carry an `rdf:JSON` literal as native JSON.
    Json,
    /// Explicitly select no type mapping.
    None,
    /// Coerce values to the supplied absolute datatype IRI.
    Datatype(String),
}

impl JsonLdTypeMapping {
    fn inverse_key(&self) -> &str {
        match self {
            Self::Id => "@id",
            Self::Vocab => "@vocab",
            Self::Json => "@json",
            Self::None => "@none",
            Self::Datatype(iri) => iri,
        }
    }
}

/// Compiled definition for one term or keyword alias.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonLdTermDefinition {
    iri_mapping: Option<String>,
    reverse_property: bool,
    prefix: bool,
    protected: bool,
    type_mapping: Option<JsonLdTypeMapping>,
    language_mapping: Option<JsonLdNullable<String>>,
    direction_mapping: Option<JsonLdNullable<JsonLdDirection>>,
    containers: BTreeSet<JsonLdContainer>,
    index_mapping: Option<String>,
    index_term: Option<String>,
    nest: Option<String>,
    scoped_context: Option<Value>,
    scoped_context_base: Option<String>,
}

impl JsonLdTermDefinition {
    /// Expanded IRI or keyword selected by this term; `None` is a null mapping.
    pub fn iri_mapping(&self) -> Option<&str> {
        self.iri_mapping.as_deref()
    }

    /// Whether the term is a reverse property.
    pub const fn is_reverse_property(&self) -> bool {
        self.reverse_property
    }

    /// Whether the term may be used as a compact-IRI prefix.
    pub const fn is_prefix(&self) -> bool {
        self.prefix
    }

    /// Whether later contexts are forbidden from changing this definition.
    pub const fn is_protected(&self) -> bool {
        self.protected
    }

    /// Optional type coercion.
    pub const fn type_mapping(&self) -> Option<&JsonLdTypeMapping> {
        self.type_mapping.as_ref()
    }

    /// Explicit language mapping; outer `None` means the member was absent.
    pub fn language_mapping(&self) -> Option<JsonLdNullable<&str>> {
        self.language_mapping.as_ref().map(|value| match value {
            JsonLdNullable::Null => JsonLdNullable::Null,
            JsonLdNullable::Value(language) => JsonLdNullable::Value(language.as_str()),
        })
    }

    /// Explicit direction mapping; outer `None` means the member was absent.
    pub const fn direction_mapping(&self) -> Option<JsonLdNullable<JsonLdDirection>> {
        match &self.direction_mapping {
            None => None,
            Some(JsonLdNullable::Null) => Some(JsonLdNullable::Null),
            Some(JsonLdNullable::Value(direction)) => Some(JsonLdNullable::Value(*direction)),
        }
    }

    /// Deterministically ordered container mapping.
    pub const fn containers(&self) -> &BTreeSet<JsonLdContainer> {
        &self.containers
    }

    /// Expanded custom index-property mapping, when configured.
    pub fn index_mapping(&self) -> Option<&str> {
        self.index_mapping.as_deref()
    }

    pub(in crate::native_codecs::jsonld) fn index_lexical(&self) -> Option<&str> {
        self.index_term.as_deref()
    }

    /// `@nest` keyword or alias used by the term.
    pub fn nest(&self) -> Option<&str> {
        self.nest.as_deref()
    }

    /// Canonical term-scoped local context, when present.
    pub const fn scoped_context(&self) -> Option<&Value> {
        self.scoped_context.as_ref()
    }

    /// Base URL retained for normative processing of the term-scoped context.
    pub fn scoped_context_base_iri(&self) -> Option<&str> {
        self.scoped_context_base.as_deref()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ActiveContext {
    original_base_iri: Option<String>,
    base_iri: Option<String>,
    base_defined: bool,
    vocab_mapping: Option<String>,
    default_language: Option<String>,
    default_direction: Option<JsonLdDirection>,
    propagate: bool,
    previous_context: Option<Arc<Self>>,
    terms: BTreeMap<String, JsonLdTermDefinition>,
    written_languages: Option<WrittenLanguages>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct WrittenLanguages {
    default: Option<String>,
    terms: BTreeMap<String, String>,
}

impl ActiveContext {
    fn new(base_iri: Option<String>) -> Self {
        Self {
            original_base_iri: base_iri.clone(),
            base_iri,
            base_defined: false,
            vocab_mapping: None,
            default_language: None,
            default_direction: None,
            propagate: true,
            previous_context: None,
            terms: BTreeMap::new(),
            written_languages: None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct InverseSelection {
    types: BTreeMap<String, Vec<String>>,
    languages: BTreeMap<String, Vec<String>>,
    fallback: BTreeMap<String, Vec<String>>,
}

type InverseContext = BTreeMap<String, BTreeMap<String, InverseSelection>>;

/// Explicit syntax and admission controls for an offline context document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonLdContextFormat {
    /// Strict JSON with the fixed context decoding limits.
    Json,
    /// YAML-LD Basic with caller-supplied native selection and admission controls.
    Yaml(super::YamlLdOptions),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ContextDocument {
    bytes: Arc<[u8]>,
    format: JsonLdContextFormat,
}

/// Immutable collection of caller-supplied context documents keyed by absolute IRI.
///
/// Construction validates identifiers and fixed resource ceilings. Compilation can
/// resolve context IRIs and `@import` only through this collection; no network loader
/// exists.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JsonLdContextRegistry {
    documents: Arc<BTreeMap<String, ContextDocument>>,
    total_bytes: usize,
}

impl JsonLdContextRegistry {
    /// Construct a duplicate-free immutable registry from JSON document bytes.
    pub fn new<I, K, B>(documents: I) -> Result<Self, RdfDiagnostic>
    where
        I: IntoIterator<Item = (K, B)>,
        K: Into<String>,
        B: Into<Vec<u8>>,
    {
        Self::new_with_limits(documents, JsonLdContextLimits::default())
    }

    /// Construct a mixed immutable registry with an explicit format per document.
    ///
    /// Original bytes count against the same fixed registry ceilings as JSON.
    /// Documents are decoded when used; no format inference or external lookup occurs.
    pub fn new_with_formats<I, K, B>(documents: I) -> Result<Self, RdfDiagnostic>
    where
        I: IntoIterator<Item = (K, B, JsonLdContextFormat)>,
        K: Into<String>,
        B: Into<Vec<u8>>,
    {
        Self::retain_documents(documents, JsonLdContextLimits::default())
    }

    fn new_with_limits<I, K, B>(
        documents: I,
        limits: JsonLdContextLimits,
    ) -> Result<Self, RdfDiagnostic>
    where
        I: IntoIterator<Item = (K, B)>,
        K: Into<String>,
        B: Into<Vec<u8>>,
    {
        Self::retain_documents(
            documents
                .into_iter()
                .map(|(iri, bytes)| (iri, bytes, JsonLdContextFormat::Json)),
            limits,
        )
    }

    fn retain_documents<I, K, B>(
        documents: I,
        limits: JsonLdContextLimits,
    ) -> Result<Self, RdfDiagnostic>
    where
        I: IntoIterator<Item = (K, B, JsonLdContextFormat)>,
        K: Into<String>,
        B: Into<Vec<u8>>,
    {
        let mut retained = BTreeMap::new();
        let mut total_bytes = 0usize;
        for (iri, bytes, format) in documents {
            if retained.len() == limits.max_registry_documents() {
                return Err(context_limit(format!(
                    "offline context registry exceeds {} documents",
                    limits.max_registry_documents()
                )));
            }
            let iri = iri.into();
            validate_absolute_iri(&iri, "offline context document IRI")?;
            let bytes = bytes.into();
            if bytes.len() > limits.max_context_bytes() {
                return Err(context_limit(format!(
                    "offline context document `{iri}` is {} bytes; limit is {}",
                    bytes.len(),
                    limits.max_context_bytes()
                )));
            }
            total_bytes = total_bytes
                .checked_add(bytes.len())
                .ok_or_else(|| context_limit("offline context registry byte count overflow"))?;
            if total_bytes > limits.max_registry_bytes() {
                return Err(context_limit(format!(
                    "offline context registry exceeds {} aggregate bytes",
                    limits.max_registry_bytes()
                )));
            }
            let document = ContextDocument {
                bytes: Arc::from(bytes),
                format,
            };
            if retained.insert(iri.clone(), document).is_some() {
                return Err(context_error(format!(
                    "duplicate offline context document IRI `{iri}`"
                )));
            }
        }
        Ok(Self {
            documents: Arc::new(retained),
            total_bytes,
        })
    }

    /// Number of registered context documents.
    pub fn len(&self) -> usize {
        self.documents.len()
    }

    /// Whether no context documents are registered.
    pub fn is_empty(&self) -> bool {
        self.documents.is_empty()
    }

    /// Aggregate number of retained original document bytes, in either format.
    pub const fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    fn get(&self, iri: &str) -> Option<&ContextDocument> {
        self.documents.get(iri)
    }
}

/// Immutable compiled JSON-LD 1.1 active and inverse context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledJsonLdContext {
    /// Includes cleared or shadowed source directives and imported contexts.
    pub(super) used_direction: bool,
    canonical_context: Value,
    active: ActiveContext,
    inverse: InverseContext,
    registry: JsonLdContextRegistry,
}

impl CompiledJsonLdContext {
    pub(super) fn track_written_languages(&mut self) {
        self.active.written_languages = Some(WrittenLanguages::default());
    }

    pub(super) fn written_default_language(&self) -> Option<&str> {
        self.active.written_languages.as_ref()?.default.as_deref()
    }

    pub(super) fn written_term_language(&self, term: &str) -> Option<&str> {
        self.active
            .written_languages
            .as_ref()?
            .terms
            .get(term)
            .map(String::as_str)
    }

    /// Compile a caller-owned context JSON value without a registry.
    pub fn compile(context: &Value, document_iri: Option<&str>) -> Result<Self, RdfDiagnostic> {
        Self::compile_with_registry(context, document_iri, &JsonLdContextRegistry::default())
    }

    /// Strictly decode and compile caller-owned JSON bytes without a registry.
    pub fn compile_json(bytes: &[u8], document_iri: Option<&str>) -> Result<Self, RdfDiagnostic> {
        Self::compile_json_with_registry(bytes, document_iri, &JsonLdContextRegistry::default())
    }

    /// Compile a context value with immutable offline context-IRI and `@import` lookup.
    pub fn compile_with_registry(
        context: &Value,
        document_iri: Option<&str>,
        registry: &JsonLdContextRegistry,
    ) -> Result<Self, RdfDiagnostic> {
        compiler::compile(
            context,
            document_iri,
            registry,
            JsonLdContextLimits::default(),
        )
    }

    /// Strictly decode and compile context JSON with immutable offline lookup.
    pub fn compile_json_with_registry(
        bytes: &[u8],
        document_iri: Option<&str>,
        registry: &JsonLdContextRegistry,
    ) -> Result<Self, RdfDiagnostic> {
        let limits = JsonLdContextLimits::default();
        let context = parse_strict_json(bytes, limits.strict_json(), "JSON-LD context")?;
        compiler::compile(&context, document_iri, registry, limits)
    }

    /// Compile a context IRI resolved solely through an immutable offline registry.
    pub fn compile_registry_context(
        context_iri: &str,
        registry: &JsonLdContextRegistry,
    ) -> Result<Self, RdfDiagnostic> {
        Self::compile_with_registry(&Value::String(context_iri.to_owned()), None, registry)
    }

    /// Compile deterministic `@prefix: true` definitions from a caller prefix map.
    pub fn from_prefixes<I, K, V>(prefixes: I) -> Result<Self, RdfDiagnostic>
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        let mut context = BTreeMap::new();
        let limits = JsonLdContextLimits::default();
        for (prefix, namespace) in prefixes {
            if context.len() == limits.max_terms() {
                return Err(context_limit(format!(
                    "JSON-LD prefix map exceeds {} entries",
                    limits.max_terms()
                )));
            }
            let prefix = prefix.into();
            let namespace = namespace.into();
            if context.contains_key(&prefix) {
                return Err(context_error(format!(
                    "duplicate JSON-LD prefix `{prefix}`"
                )));
            }
            let definition = Value::Object(
                BTreeMap::from([
                    ("@id".to_owned(), Value::String(namespace)),
                    ("@prefix".to_owned(), Value::Bool(true)),
                ])
                .into_iter()
                .collect(),
            );
            context.insert(prefix, definition);
        }
        Self::compile(&Value::Object(context.into_iter().collect()), None)
    }

    /// Canonical caller context retained for deterministic emission.
    pub const fn canonical_context(&self) -> &Value {
        &self.canonical_context
    }

    /// Immutable offline registry retained for term-scoped context reuse.
    pub const fn registry(&self) -> &JsonLdContextRegistry {
        &self.registry
    }

    /// Canonical compact JSON bytes for the retained context.
    pub fn canonical_json(&self) -> String {
        purrdf_lex::json::write_compact(&self.canonical_context)
    }

    /// Active base IRI, when configured.
    pub fn base_iri(&self) -> Option<&str> {
        self.active.base_iri.as_deref()
    }

    pub(in crate::native_codecs) fn original_document_iri(&self) -> Option<&str> {
        self.active.original_base_iri.as_deref()
    }

    pub(in crate::native_codecs::jsonld) fn with_frame_base_fallback(
        &self,
        base: Option<&str>,
    ) -> Result<Self, RdfDiagnostic> {
        if let Some(base) = base {
            purrdf_iri::BaseIri::parse(base)
                .map_err(|cause| context_error(format!("invalid framing base: {cause}")))?;
        }
        let mut context = self.clone();
        if context.active.base_iri.is_none() && !context.active.base_defined {
            context.active.base_iri = base.map(str::to_owned);
            if context.active.original_base_iri.is_none() {
                context.active.original_base_iri = base.map(str::to_owned);
            }
        }
        Ok(context)
    }

    /// Compile an output context with independent retrieval and semantic bases.
    /// The retrieval URL resolves offline context references; the initial semantic
    /// base governs document IRIs until the context's own base or null replaces it.
    /// # Errors
    /// Preserves native context, absolute-IRI and compilation-limit refusals.
    pub fn compile_with_bases(
        context: &Value,
        retrieval_base: Option<&str>,
        output_base: Option<&str>,
        registry: &JsonLdContextRegistry,
    ) -> Result<Self, RdfDiagnostic> {
        compiler::compile_with_bases(
            context,
            retrieval_base,
            output_base,
            registry,
            JsonLdContextLimits::default(),
        )
    }

    /// Active vocabulary mapping, when configured.
    pub fn vocab_mapping(&self) -> Option<&str> {
        self.active.vocab_mapping.as_deref()
    }

    /// Active default language, normalized to lowercase.
    pub fn default_language(&self) -> Option<&str> {
        self.active.default_language.as_deref()
    }

    /// Active default base direction.
    pub const fn default_direction(&self) -> Option<JsonLdDirection> {
        self.active.default_direction
    }

    /// Whether this context propagates to nested node objects.
    pub const fn propagates(&self) -> bool {
        self.active.propagate
    }

    /// Whether `@propagate: false` retained a previous active context.
    pub const fn has_previous_context(&self) -> bool {
        self.active.previous_context.is_some()
    }

    /// Deterministically ordered compiled term definitions.
    pub const fn terms(&self) -> &BTreeMap<String, JsonLdTermDefinition> {
        &self.active.terms
    }

    /// Definition for a term or keyword alias.
    pub fn term(&self, term: &str) -> Option<&JsonLdTermDefinition> {
        self.active.terms.get(term)
    }

    /// Compile the term-scoped context attached to `term` over this active context.
    ///
    /// Returns `None` when the term has no scoped context. Offline registry and base-URL
    /// state are retained; protected definitions may be overridden as required by the
    /// JSON-LD 1.1 scoped-context algorithm.
    pub fn scoped_context(&self, term: &str) -> Result<Option<Self>, RdfDiagnostic> {
        let Some(definition) = self.term(term) else {
            return Ok(None);
        };
        compiler::compile_scoped(self, definition)
    }

    /// Apply a node-local context over this compiled active context.
    pub fn apply_local_context(&self, context: &Value) -> Result<Self, RdfDiagnostic> {
        compiler::apply_context(self, context, self.base_iri(), false, true)
    }

    pub(in crate::native_codecs::jsonld) fn apply_document_context(
        &self,
        context: &Value,
        document_url: Option<&str>,
    ) -> Result<Self, RdfDiagnostic> {
        compiler::apply_context(self, context, document_url, false, true)
    }

    pub(in crate::native_codecs::jsonld) fn apply_type_scope(
        &self,
        definition: &JsonLdTermDefinition,
        propagate: bool,
    ) -> Result<Self, RdfDiagnostic> {
        // Structural callers filter immutable definitions for a scoped context.
        compiler::apply_context(
            self,
            definition
                .scoped_context
                .as_ref()
                .expect("type-scoped definition"),
            definition.scoped_context_base.as_deref(),
            false,
            propagate,
        )
    }

    pub(in crate::native_codecs::jsonld) fn apply_property_scope(
        &self,
        definition: &JsonLdTermDefinition,
    ) -> Result<Self, RdfDiagnostic> {
        // Structural callers filter immutable definitions for a scoped context.
        compiler::apply_context(
            self,
            definition
                .scoped_context
                .as_ref()
                .expect("property-scoped definition"),
            definition.scoped_context_base.as_deref(),
            true,
            true,
        )
    }

    pub(in crate::native_codecs::jsonld) fn previous_context(&self) -> Option<Self> {
        compiler::previous_context(self)
    }

    /// Active context inherited by a nested node object under `@propagate` rules.
    #[must_use]
    pub fn child_context(&self) -> Self {
        compiler::child_context(self)
    }

    /// Expand an IRI, compact IRI, term, or keyword under this active context.
    ///
    /// `vocab` selects vocabulary-relative term expansion; `document_relative`
    /// selects resolution against the active `@base`. A null term mapping returns
    /// `Ok(None)`.
    pub fn expand_iri(
        &self,
        value: &str,
        vocab: bool,
        document_relative: bool,
    ) -> Result<Option<String>, RdfDiagnostic> {
        compiler::expand_iri(&self.active, value, vocab, document_relative)
    }

    /// Compact one absolute IRI without an associated value.
    ///
    /// This follows JSON-LD's `value = null` compaction branches. Vocabulary
    /// positions consult the inverse context and prefix definitions; document
    /// positions compact against `@base` where the round-trip is exact.
    pub fn compact_iri(&self, iri: &str, vocab: bool) -> Result<String, RdfDiagnostic> {
        compiler::compact_iri(&self.active, &self.inverse, iri, vocab, None, true)
    }

    /// Compact an absolute vocabulary IRI using explicit inverse-context value-shape
    /// preferences.
    ///
    /// A present selection represents an associated non-null value. `None` has the
    /// same `value = null` semantics as [`Self::compact_iri`].
    pub fn compact_iri_with_selection(
        &self,
        iri: &str,
        vocab: bool,
        selection: Option<&JsonLdTermSelection>,
    ) -> Result<String, RdfDiagnostic> {
        compiler::compact_iri(&self.active, &self.inverse, iri, vocab, selection, true)
    }

    pub(in crate::native_codecs::jsonld) fn compact_document_iri(
        &self,
        iri: &str,
        vocab: bool,
        relative: bool,
    ) -> Result<String, RdfDiagnostic> {
        compiler::compact_iri(&self.active, &self.inverse, iri, vocab, None, relative)
    }

    pub(in crate::native_codecs::jsonld) fn compact_property_iri(
        &self,
        iri: &str,
        value: &Value,
        reverse: bool,
        json_eligible: bool,
        used_lists: &[String],
    ) -> Result<String, RdfDiagnostic> {
        selection::compact(self, iri, value, reverse, json_eligible, used_lists)
    }

    pub(in crate::native_codecs::jsonld) fn property_uses_explicit_values(
        &self,
        term: &str,
        value: &Value,
    ) -> Result<bool, RdfDiagnostic> {
        selection::explicit_values(self, term, value)
    }

    pub(in crate::native_codecs::jsonld) fn property_keeps_index(
        &self,
        term: &str,
        value: &Value,
    ) -> Result<bool, RdfDiagnostic> {
        selection::keep_index(self, term, value)
    }

    fn compact_property_accepting(
        &self,
        iri: &str,
        selection: &JsonLdTermSelection,
        accept: impl Fn(&str) -> bool,
    ) -> Result<String, RdfDiagnostic> {
        compiler::compact_iri_accepting(
            &self.active,
            &self.inverse,
            iri,
            true,
            Some(selection),
            true,
            accept,
        )
    }
}

/// Inverse-context branch used while selecting a compact term.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonLdTermSelectionKind {
    /// Select by type coercion (`@id`, `@vocab`, datatype, or `@none`).
    Type,
    /// Select by language/base-direction preference.
    Language,
    /// Select the shortest/lexically first term independent of value coercion.
    Any,
}

/// Ordered inverse-context preferences for one IRI-compaction decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonLdTermSelection {
    containers: Vec<String>,
    kind: JsonLdTermSelectionKind,
    preferred_values: Vec<String>,
}

impl JsonLdTermSelection {
    /// Construct an ordered selection from container sets and preferred inverse keys.
    ///
    /// An empty container set is represented as JSON-LD's `@none` container. Container
    /// sets and preference values retain caller order; members inside each set are
    /// canonicalized lexically.
    pub fn new<I, C, P, S>(
        containers: I,
        kind: JsonLdTermSelectionKind,
        preferred_values: P,
    ) -> Self
    where
        I: IntoIterator<Item = C>,
        C: IntoIterator<Item = JsonLdContainer>,
        P: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let containers = containers
            .into_iter()
            .map(|container| {
                let mut values: Vec<&str> =
                    container.into_iter().map(JsonLdContainer::as_str).collect();
                if values.is_empty() {
                    "@none".to_owned()
                } else {
                    values.sort_unstable();
                    values.concat()
                }
            })
            .collect();
        Self {
            containers,
            kind,
            preferred_values: preferred_values.into_iter().map(Into::into).collect(),
        }
    }

    /// Ordered canonical container keys consulted by inverse selection.
    pub fn container_keys(&self) -> &[String] {
        &self.containers
    }

    /// Selected inverse-context branch.
    pub const fn kind(&self) -> JsonLdTermSelectionKind {
        self.kind
    }

    /// Ordered type or language/direction preference keys.
    pub fn preferred_values(&self) -> &[String] {
        &self.preferred_values
    }
}

/// `value` with every object's members ordered by name: the order the context
/// algorithms walk and the retained context is emitted in. A repeated member name is
/// refused, since a JSON-LD context names each term and keyword once (RFC 7493 §2.3).
fn canonicalize(value: &Value) -> Result<Value, RdfDiagnostic> {
    let mut work = vec![value];
    while let Some(value) = work.pop() {
        match value {
            Value::Array(items) => work.extend(items),
            Value::Object(object) => {
                if let Some(name) = object.first_duplicate() {
                    return Err(context_error(format!(
                        "JSON-LD context repeats the member `{name}`"
                    )));
                }
                work.extend(object.values());
            }
            _ => {}
        }
    }
    let mut canonical = value.clone();
    canonical.sort_keys();
    Ok(canonical)
}

pub(super) fn parse_document(
    bytes: &[u8],
    limits: &JsonLdDocumentLimits,
) -> Result<Value, RdfDiagnostic> {
    let limits = (*limits).clamped();
    parse_strict_json(
        bytes,
        StrictJsonLimits {
            bytes: ByteLimit::new(limits.max_bytes),
            depth: limits.max_depth,
            values: limits.max_values,
            string_bytes: limits.max_string_bytes,
        },
        "JSON-LD document",
    )
}

fn validate_absolute_iri(iri: &str, description: &str) -> Result<(), RdfDiagnostic> {
    match purrdf_iri::BaseIri::parse(iri) {
        Ok(_) => Ok(()),
        Err(purrdf_iri::IriError::NonAbsoluteBase(_)) => Err(context_error(format!(
            "{description} must be absolute: `{iri}`"
        ))),
        Err(source) => Err(context_error(format!(
            "invalid {description} `{iri}`: {source}"
        ))),
    }
}

/// Admit the reference written verbatim into a single-line YAML editor comment.
pub(super) fn validate_yaml_schema_url(schema_url: &str) -> Result<(), RdfDiagnostic> {
    if schema_url.is_empty()
        || schema_url.chars().any(char::is_whitespace)
        || purrdf_iri::parse(schema_url).is_err()
    {
        return Err(context_error(format!(
            "invalid YAML-LD schema IRI reference `{schema_url}`"
        )));
    }
    Ok(())
}

fn context_error(message: impl Into<String>) -> RdfDiagnostic {
    RdfDiagnostic::error("jsonld-context-invalid", message)
}

fn context_limit(message: impl Into<String>) -> RdfDiagnostic {
    RdfDiagnostic::error("jsonld-context-limit", message)
}
