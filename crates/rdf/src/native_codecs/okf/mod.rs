// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Native Open Knowledge Format (OKF) Markdown-bundle codec.
//!
//! OKF is a deterministic in-memory bundle of UTF-8 Markdown documents with YAML
//! frontmatter. This module deliberately owns no filesystem API: callers can map
//! [`OkfBundle`] entries to directories, archives, browser
//! storage, or another transport without making the release crate non-wasm. The RDF vocabulary and
//! document base are mandatory caller configuration; PurRDF provides no namespace
//! default and mints no vocabulary IRI.

mod reader;
mod writer;

use purrdf_iri::percent;
use std::collections::{BTreeMap, BTreeSet};

pub use reader::lift_okf_bundle;
pub use writer::{OkfWriteOutcome, OkfWriter, write_okf_bundle};

use crate::LossLedger;

/// Maximum number of documents accepted by one in-memory bundle.
pub const MAX_OKF_DOCUMENTS: usize = 65_536;
/// Maximum UTF-8 byte length of one Markdown document.
pub const MAX_OKF_DOCUMENT_BYTES: usize = 16 * 1024 * 1024;
/// Maximum aggregate UTF-8 byte length of one bundle.
pub const MAX_OKF_BUNDLE_BYTES: usize = 256 * 1024 * 1024;
/// Maximum UTF-8 byte length of one relative bundle path.
pub const MAX_OKF_PATH_BYTES: usize = 4_096;
/// Maximum YAML-frontmatter byte length of one document.
pub const MAX_OKF_FRONTMATTER_BYTES: usize = 1024 * 1024;
/// Maximum number of YAML nodes in one document's frontmatter.
pub const MAX_OKF_YAML_NODES: usize = 65_536;
/// Maximum YAML nesting depth in one document's frontmatter.
pub const MAX_OKF_YAML_DEPTH: usize = 64;
/// Maximum number of Markdown links scanned from one document body.
pub const MAX_OKF_LINKS_PER_DOCUMENT: usize = 65_536;

const RESERVED_PROFILE_KEYS: &[&str] = &[
    "body",
    "json",
    "linkOccurrence",
    "linkText",
    "links",
    "path",
];

/// A typed failure from OKF configuration, parsing, lifting or writing.
#[derive(Clone, Debug)]
pub struct OkfError {
    detail: String,
    reason: OkfReason,
}

#[derive(Clone, Debug)]
enum LimitResource {
    Bytes(&'static str),
    Count(&'static str),
}
#[derive(Clone, Debug)]
enum OkfReason {
    Message,
    Term {
        index: usize,
        role: &'static str,
    },
    Native(Box<OkfNative>),
    DuplicateResource {
        path: String,
        first_path: String,
        iri: String,
    },
    DanglingLink {
        path: String,
        target: String,
        resolved: String,
        ordinal: usize,
    },
    Link {
        code: &'static str,
        path: String,
        target: String,
        offset: Option<usize>,
    },
    Path {
        code: &'static str,
        path: String,
    },
    Field {
        code: &'static str,
        path: String,
        key: String,
    },
    Limit {
        resource: LimitResource,
        path: String,
        actual: usize,
        maximum: usize,
    },
    Number {
        code: &'static str,
        lexical: String,
        replacement: Option<String>,
    },
    Storage(purrdf_lex::allocation::StorageError),
}

#[derive(Clone, Debug)]
struct OkfNative {
    context: Context,
    cause: purrdf_lex::allocation::NativeCause,
}

#[derive(Clone, Debug)]
enum Context {
    Iri { label: String, value: String },
    Frontmatter { path: String },
    Timestamp { path: String, text: String },
    Literal { datatype: String, lexical: String },
    Decimal { lexical: String },
    Json { lexical: String },
    Number,
    Sink,
}

impl OkfError {
    /// An error whose whole message is `detail`.
    pub fn new(detail: impl Into<String>) -> Self {
        Self {
            detail: detail.into(),
            reason: OkfReason::Message,
        }
    }

    /// The human-readable message, verbatim.
    #[must_use]
    pub fn detail(&self) -> &str {
        &self.detail
    }

    fn retain(
        detail: String,
        payload: impl FnOnce(
            &mut purrdf_lex::allocation::Memory<'_, purrdf_lex::allocation::Resident>,
        ) -> Result<OkfReason, purrdf_lex::allocation::StorageError>,
    ) -> Self {
        match payload(&mut purrdf_lex::allocation::Memory::new(
            &mut purrdf_lex::allocation::Resident,
        )) {
            Ok(reason) => Self { detail, reason },
            Err(storage) => Self {
                detail: storage.to_string(),
                reason: OkfReason::Storage(storage),
            },
        }
    }

    fn limit(
        detail: String,
        resource: LimitResource,
        path: &str,
        actual: usize,
        maximum: usize,
    ) -> Self {
        Self::retain(detail, |m| {
            Ok(OkfReason::Limit {
                resource,
                path: m.string(path)?,
                actual,
                maximum,
            })
        })
    }

    fn path(detail: String, code: &'static str, path: &str) -> Self {
        Self::retain(detail, |m| {
            Ok(OkfReason::Path {
                code,
                path: m.string(path)?,
            })
        })
    }
    fn field(detail: String, code: &'static str, path: &str, key: &str) -> Self {
        Self::retain(detail, |m| {
            Ok(OkfReason::Field {
                code,
                path: m.string(path)?,
                key: m.string(key)?,
            })
        })
    }
    fn number(
        detail: String,
        code: &'static str,
        lexical: &str,
        replacement: Option<String>,
    ) -> Self {
        Self::retain(detail, |m| {
            Ok(OkfReason::Number {
                code,
                lexical: m.string(lexical)?,
                replacement,
            })
        })
    }

    fn link(
        detail: String,
        code: &'static str,
        path: &str,
        target: &str,
        offset: Option<usize>,
    ) -> Self {
        Self::retain(detail, |m| {
            Ok(OkfReason::Link {
                code,
                path: m.string(path)?,
                target: m.string(target)?,
                offset,
            })
        })
    }

    fn term(detail: String, index: usize, role: &'static str) -> Self {
        Self {
            detail,
            reason: OkfReason::Term { index, role },
        }
    }

    fn native(
        detail: String,
        error: impl thin_rust_error::NativeError + 'static,
        context: impl FnOnce(
            &mut purrdf_lex::allocation::Memory<'_, purrdf_lex::allocation::Resident>,
        ) -> Result<Context, purrdf_lex::allocation::StorageError>,
    ) -> Self {
        Self::retain(detail, |memory| {
            let context = context(memory)?;
            let cause = purrdf_lex::allocation::retain_native_cause(error)?;
            memory
                .boxed(OkfNative { context, cause })
                .map(OkfReason::Native)
        })
    }

    fn decimal(
        detail: String,
        lexical: &str,
        error: impl thin_rust_error::NativeError + 'static,
    ) -> Self {
        Self::native(detail, error, |memory| {
            Ok(Context::Decimal {
                lexical: memory.string(lexical)?,
            })
        })
    }
    fn literal(
        detail: String,
        datatype: &str,
        lexical: &str,
        error: impl thin_rust_error::NativeError + 'static,
    ) -> Self {
        Self::native(detail, error, |memory| {
            Ok(Context::Literal {
                datatype: memory.string(datatype)?,
                lexical: memory.string(lexical)?,
            })
        })
    }

    fn native_cause(&self) -> Option<&(dyn thin_rust_error::NativeError + 'static)> {
        match &self.reason {
            OkfReason::Native(native) => Some(&**native.cause),
            OkfReason::Storage(storage) => Some(storage),
            OkfReason::Message
            | OkfReason::Term { .. }
            | OkfReason::DuplicateResource { .. }
            | OkfReason::DanglingLink { .. }
            | OkfReason::Link { .. }
            | OkfReason::Field { .. }
            | OkfReason::Number { .. }
            | OkfReason::Limit { .. }
            | OkfReason::Path { .. } => None,
        }
    }
}

impl PartialEq for OkfError {
    fn eq(&self, other: &Self) -> bool {
        self.detail == other.detail
    }
}
impl Eq for OkfError {}

impl std::fmt::Display for OkfError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.detail())
    }
}

thin_rust_error::error_sources!(OkfError,native native_cause);

impl thin_rust_error::StructuredError for OkfError {
    fn visit<'e>(&'e self, visitor: &mut dyn thin_rust_error::ErrorVisitor<'e>) {
        use thin_rust_error::ErrorValue;
        match &self.reason {
            OkfReason::Message => {
                visitor.variant("message-OkfError");
                visitor.value(Some("detail"), ErrorValue::Message(self.detail()));
            }
            OkfReason::Term { index, role } => {
                visitor.variant("okf-writer-term");
                visitor.value(Some("index"), ErrorValue::Unsigned(*index as u128));
                visitor.value(Some("role"), ErrorValue::Code(role));
            }
            OkfReason::DuplicateResource {
                path,
                first_path,
                iri,
            } => {
                visitor.variant("okf-duplicate-resource");
                visitor.value(Some("path"), ErrorValue::Text(path));
                visitor.value(Some("first_path"), ErrorValue::Text(first_path));
                visitor.value(Some("iri"), ErrorValue::Identifier(iri));
            }
            OkfReason::DanglingLink {
                path,
                target,
                resolved,
                ordinal,
            } => {
                visitor.variant("okf-dangling-link");
                visitor.value(Some("path"), ErrorValue::Text(path));
                visitor.value(Some("target"), ErrorValue::Text(target));
                visitor.value(Some("resolved"), ErrorValue::Text(resolved));
                visitor.value(Some("ordinal"), ErrorValue::Unsigned(*ordinal as u128));
            }
            OkfReason::Link {
                code,
                path,
                target,
                offset,
            } => {
                visitor.variant(code);
                visitor.value(Some("path"), ErrorValue::Text(path));
                visitor.value(Some("target"), ErrorValue::Text(target));
                visitor.value(
                    Some("offset"),
                    offset.map_or(ErrorValue::Absent, |n| ErrorValue::ByteCount(n as u128)),
                );
            }
            OkfReason::Path { code, path } => {
                visitor.variant(code);
                visitor.value(Some("path"), ErrorValue::Text(path));
            }
            OkfReason::Field { code, path, key } => {
                visitor.variant(code);
                visitor.value(Some("path"), ErrorValue::Text(path));
                visitor.value(Some("key"), ErrorValue::Text(key));
            }
            OkfReason::Number {
                code,
                lexical,
                replacement,
            } => {
                visitor.variant(code);
                visitor.value(Some("lexical"), ErrorValue::Text(lexical));
                visitor.value(
                    Some("replacement"),
                    replacement
                        .as_deref()
                        .map_or(ErrorValue::Absent, ErrorValue::Text),
                );
            }
            OkfReason::Limit {
                resource,
                path,
                actual,
                maximum,
            } => {
                visitor.variant("okf-limit");
                let (resource, bytes) = match resource {
                    LimitResource::Bytes(code) => (*code, true),
                    LimitResource::Count(code) => (*code, false),
                };
                visitor.value(Some("resource"), ErrorValue::Code(resource));
                visitor.value(Some("path"), ErrorValue::Text(path));
                let quantity = if bytes {
                    ErrorValue::ByteCount
                } else {
                    ErrorValue::Unsigned
                };
                visitor.value(Some("actual"), quantity(*actual as u128));
                visitor.value(Some("maximum"), quantity(*maximum as u128));
            }
            OkfReason::Storage(_) => visitor.variant("okf-storage"),
            OkfReason::Native(native) => match &native.context {
                Context::Iri { label, value } => {
                    visitor.variant("okf-iri");
                    visitor.value(Some("label"), ErrorValue::Text(label));
                    visitor.value(Some("value"), ErrorValue::Identifier(value));
                }
                Context::Frontmatter { path } => {
                    visitor.variant("okf-frontmatter");
                    visitor.value(Some("path"), ErrorValue::Text(path));
                }
                Context::Timestamp { path, text } => {
                    visitor.variant("okf-timestamp");
                    visitor.value(Some("path"), ErrorValue::Text(path));
                    visitor.value(Some("lexical"), ErrorValue::Text(text));
                }
                Context::Literal { datatype, lexical } => {
                    visitor.variant("okf-literal");
                    visitor.value(Some("datatype"), ErrorValue::Identifier(datatype));
                    visitor.value(Some("lexical"), ErrorValue::Text(lexical));
                }
                Context::Decimal { lexical } => {
                    visitor.variant("okf-decimal");
                    visitor.value(Some("lexical"), ErrorValue::Text(lexical));
                }
                Context::Json { lexical } => {
                    visitor.variant("okf-json");
                    visitor.value(Some("lexical"), ErrorValue::Text(lexical));
                }
                Context::Number => visitor.variant("okf-number"),
                Context::Sink => visitor.variant("okf-event-sink"),
            },
        }
        if let Some(cause) = self.native_cause() {
            visitor.value(Some("cause"), ErrorValue::Cause(cause));
        }
    }
}

pub(super) fn decimal_lexical_from_f64(value: f64) -> Result<String, OkfError> {
    if !value.is_finite() {
        return Err(OkfError::new(
            "non-finite YAML numbers are not valid OKF values",
        ));
    }
    expand_decimal_exponent(&value.to_string())
}

fn expand_decimal_exponent(lexical: &str) -> Result<String, OkfError> {
    let Some(exponent_offset) = lexical.find(['e', 'E']) else {
        return Ok(lexical.to_owned());
    };
    let (mantissa, exponent) = lexical.split_at(exponent_offset);
    let exponent = exponent[1..].parse::<i32>().map_err(|error| {
        OkfError::decimal(
            format!("invalid internal OKF decimal exponent `{lexical}`: {error}"),
            lexical,
            error,
        )
    })?;
    let (sign, unsigned) = if let Some(unsigned) = mantissa.strip_prefix('-') {
        ("-", unsigned)
    } else {
        ("", mantissa.strip_prefix('+').unwrap_or(mantissa))
    };
    if unsigned.is_empty()
        || unsigned.matches('.').count() > 1
        || !unsigned
            .bytes()
            .all(|byte| byte == b'.' || byte.is_ascii_digit())
    {
        return Err(OkfError::new(format!(
            "invalid internal OKF decimal mantissa `{lexical}`"
        )));
    }

    let digits_before_decimal = unsigned.find('.').unwrap_or(unsigned.len());
    let digits: String = unsigned.chars().filter(|ch| *ch != '.').collect();
    if digits.is_empty() {
        return Err(OkfError::new(format!(
            "invalid internal OKF decimal mantissa `{lexical}`"
        )));
    }
    let decimal_position = i64::try_from(digits_before_decimal)
        .map_err(|_| OkfError::new("internal OKF decimal position overflow"))?
        .checked_add(i64::from(exponent))
        .ok_or_else(|| OkfError::new("internal OKF decimal exponent overflow"))?;

    let mut expanded = String::with_capacity(sign.len() + digits.len() + 2);
    expanded.push_str(sign);
    if decimal_position <= 0 {
        expanded.push_str("0.");
        let zeros = usize::try_from(-decimal_position)
            .map_err(|_| OkfError::new("internal OKF decimal padding overflow"))?;
        expanded.extend(std::iter::repeat_n('0', zeros));
        expanded.push_str(&digits);
        return Ok(expanded);
    }

    let decimal_position = usize::try_from(decimal_position)
        .map_err(|_| OkfError::new("internal OKF decimal position overflow"))?;
    if decimal_position >= digits.len() {
        expanded.push_str(&digits);
        expanded.extend(std::iter::repeat_n('0', decimal_position - digits.len()));
    } else {
        let (integer, fraction) = digits.split_at(decimal_position);
        expanded.push_str(integer);
        expanded.push('.');
        expanded.push_str(fraction);
    }
    Ok(expanded)
}

/// Mandatory caller-owned OKF vocabulary and frontmatter profile.
///
/// There is intentionally no [`Default`] implementation. The caller must choose
/// the namespace from which profile predicate IRIs are derived, the base used for
/// documents without an explicit `resource`, and the exact set of frontmatter keys
/// the application recognizes. `type` is always required; unrecognized authored
/// keys hard-fail instead of leaking into an invented vocabulary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OkfConfig {
    namespace: String,
    document_base_iri: String,
    recognized_keys: BTreeSet<String>,
    predicates: BTreeMap<String, String>,
    path_predicate: String,
    body_predicate: String,
    links_predicate: String,
    link_text_predicate: String,
    link_occurrence_predicate: String,
    json_datatype: String,
}

impl OkfConfig {
    /// Validate and construct a mandatory OKF profile.
    ///
    /// # Errors
    ///
    /// Returns [`OkfError`] when either IRI is not absolute, a namespace/base does
    /// not end in a safe joining delimiter (`#`, `/`, or `:`), `type` is absent,
    /// or a recognized key is unsafe/reserved.
    pub fn new<I, S>(
        namespace: impl Into<String>,
        document_base_iri: impl Into<String>,
        recognized_keys: I,
    ) -> Result<Self, OkfError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let namespace = namespace.into();
        let document_base_iri = document_base_iri.into();
        validate_join_base("OKF namespace", &namespace)?;
        validate_join_base("OKF document base IRI", &document_base_iri)?;

        let recognized_keys: BTreeSet<String> =
            recognized_keys.into_iter().map(Into::into).collect();
        if !recognized_keys.contains("type") {
            return Err(OkfError::new(
                "OKF recognized-frontmatter profile must include the required `type` key",
            ));
        }
        if recognized_keys.len() > MAX_OKF_YAML_NODES {
            return Err(OkfError::new(format!(
                "OKF recognized-frontmatter profile has {} keys; limit is {MAX_OKF_YAML_NODES}",
                recognized_keys.len()
            )));
        }

        let mut predicates = BTreeMap::new();
        for key in &recognized_keys {
            validate_profile_key(key)?;
            if RESERVED_PROFILE_KEYS.contains(&key.as_str()) {
                return Err(OkfError::new(format!(
                    "OKF frontmatter key `{key}` is reserved for the RDF bundle profile"
                )));
            }
            let iri = format!("{namespace}{key}");
            validate_absolute_iri("OKF predicate", &iri)?;
            predicates.insert(key.clone(), iri);
        }

        let system_iri = |local: &str| -> Result<String, OkfError> {
            let iri = format!("{namespace}{local}");
            validate_absolute_iri("OKF system predicate", &iri)?;
            Ok(iri)
        };
        let path_predicate = system_iri("path")?;
        let body_predicate = system_iri("body")?;
        let links_predicate = system_iri("links")?;
        let link_text_predicate = system_iri("linkText")?;
        let link_occurrence_predicate = system_iri("linkOccurrence")?;
        let json_datatype = system_iri("json")?;

        Ok(Self {
            namespace,
            document_base_iri,
            recognized_keys,
            predicates,
            path_predicate,
            body_predicate,
            links_predicate,
            link_text_predicate,
            link_occurrence_predicate,
            json_datatype,
        })
    }

    /// The caller-supplied vocabulary namespace.
    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    /// The caller-supplied document base used when `resource` is absent.
    pub fn document_base_iri(&self) -> &str {
        &self.document_base_iri
    }

    /// Recognized frontmatter keys in deterministic lexical order.
    pub fn recognized_keys(&self) -> impl ExactSizeIterator<Item = &str> {
        self.recognized_keys.iter().map(String::as_str)
    }

    /// The configured predicate IRI for a recognized frontmatter key.
    pub fn predicate_iri(&self, key: &str) -> Option<&str> {
        self.predicates.get(key).map(String::as_str)
    }

    /// Profile predicate carrying a document's normalized bundle path.
    pub fn path_predicate(&self) -> &str {
        &self.path_predicate
    }

    /// Profile predicate carrying the authoritative Markdown body literal.
    pub fn body_predicate(&self) -> &str {
        &self.body_predicate
    }

    /// Profile predicate carrying a relative Markdown-link edge.
    pub fn links_predicate(&self) -> &str {
        &self.links_predicate
    }

    /// Annotation predicate carrying a Markdown link's visible text.
    pub fn link_text_predicate(&self) -> &str {
        &self.link_text_predicate
    }

    /// Annotation predicate carrying a Markdown link's one-based occurrence.
    pub fn link_occurrence_predicate(&self) -> &str {
        &self.link_occurrence_predicate
    }

    /// Datatype IRI used for canonical JSON representations of structured YAML.
    pub fn json_datatype(&self) -> &str {
        &self.json_datatype
    }

    pub(super) fn recognizes(&self, key: &str) -> bool {
        self.recognized_keys.contains(key)
    }

    pub(super) fn key_for_predicate<'a>(&'a self, iri: &str) -> Option<&'a str> {
        let local = iri.strip_prefix(&self.namespace)?;
        self.recognized_keys.get(local).map(String::as_str)
    }
}

/// A deterministic, validated in-memory OKF Markdown bundle.
///
/// Paths are normalized POSIX-relative `.md` names and iteration is lexical by
/// path. Documents are UTF-8 [`String`] values, so invalid body/frontmatter bytes
/// cannot enter the codec. Construction enforces the public resource limits. The
/// [`Default`] bundle is empty.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OkfBundle {
    documents: BTreeMap<String, String>,
    total_bytes: usize,
}

impl OkfBundle {
    /// Construct a bundle from path/document pairs.
    ///
    /// # Errors
    ///
    /// Returns [`OkfError`] on a duplicate/unsafe path or a resource-limit breach.
    pub fn from_documents<I, P, D>(documents: I) -> Result<Self, OkfError>
    where
        I: IntoIterator<Item = (P, D)>,
        P: Into<String>,
        D: Into<String>,
    {
        let mut bundle = Self::default();
        for (path, document) in documents {
            bundle.insert(path, document)?;
        }
        Ok(bundle)
    }

    /// Insert one document while preserving all path and size invariants.
    ///
    /// # Errors
    ///
    /// Returns [`OkfError`] on a duplicate/unsafe path or a resource-limit breach.
    pub fn insert(
        &mut self,
        path: impl Into<String>,
        document: impl Into<String>,
    ) -> Result<(), OkfError> {
        let path = path.into();
        let document = document.into();
        validate_relative_markdown_path(&path)?;
        if self.documents.contains_key(&path) {
            return Err(OkfError::path(
                format!("duplicate OKF document path `{path}`"),
                "okf-duplicate-path",
                &path,
            ));
        }
        if self.documents.len() >= MAX_OKF_DOCUMENTS {
            return Err(OkfError::limit(
                format!("OKF bundle exceeds the {MAX_OKF_DOCUMENTS}-document limit"),
                LimitResource::Count("documents"),
                &path,
                self.documents.len() + 1,
                MAX_OKF_DOCUMENTS,
            ));
        }
        if document.len() > MAX_OKF_DOCUMENT_BYTES {
            return Err(OkfError::limit(
                format!(
                    "OKF document `{path}` is {} bytes; limit is {MAX_OKF_DOCUMENT_BYTES}",
                    document.len()
                ),
                LimitResource::Bytes("document-bytes"),
                &path,
                document.len(),
                MAX_OKF_DOCUMENT_BYTES,
            ));
        }
        let total = self
            .total_bytes
            .checked_add(document.len())
            .ok_or_else(|| OkfError::new("OKF bundle byte count overflow"))?;
        if total > MAX_OKF_BUNDLE_BYTES {
            return Err(OkfError::limit(
                format!("OKF bundle is {total} bytes; limit is {MAX_OKF_BUNDLE_BYTES}"),
                LimitResource::Bytes("bundle-bytes"),
                &path,
                total,
                MAX_OKF_BUNDLE_BYTES,
            ));
        }
        self.total_bytes = total;
        self.documents.insert(path, document);
        Ok(())
    }

    /// Borrow a document by its normalized path.
    pub fn get(&self, path: &str) -> Option<&str> {
        self.documents.get(path).map(String::as_str)
    }

    /// Documents in deterministic lexical path order.
    pub fn documents(&self) -> impl ExactSizeIterator<Item = (&str, &str)> {
        self.documents
            .iter()
            .map(|(path, document)| (path.as_str(), document.as_str()))
    }

    /// Number of documents in the bundle.
    pub fn len(&self) -> usize {
        self.documents.len()
    }

    /// Whether the bundle contains no documents.
    pub fn is_empty(&self) -> bool {
        self.documents.is_empty()
    }

    /// Aggregate UTF-8 byte length of all documents.
    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }
}

/// Report from lifting an OKF bundle through an RDF event sink.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OkfReadOutcome {
    /// Always-computed runtime loss ledger.
    pub losses: LossLedger,
    /// Number of concept documents emitted into the sink.
    pub documents: usize,
    /// Number of frontmatter-less navigation indexes explicitly skipped.
    pub navigation_pages: usize,
    /// Whether the sink requested early cancellation. A cancelled drive is not
    /// finished, matching the [`purrdf_events::RdfEventSource`] contract.
    pub cancelled: bool,
}

pub(super) fn validate_relative_markdown_path(path: &str) -> Result<(), OkfError> {
    if path.is_empty() {
        return Err(OkfError::path(
            "OKF document path must not be empty".to_owned(),
            "okf-path-empty",
            path,
        ));
    }
    if path.len() > MAX_OKF_PATH_BYTES {
        return Err(OkfError::limit(
            format!(
                "OKF document path is {} bytes; limit is {MAX_OKF_PATH_BYTES}",
                path.len()
            ),
            LimitResource::Bytes("path-bytes"),
            path,
            path.len(),
            MAX_OKF_PATH_BYTES,
        ));
    }
    if path.starts_with('/')
        || path.contains('\\')
        || path.contains('\0')
        || path
            .split('/')
            .any(|component| component.is_empty() || component == "." || component == "..")
    {
        return Err(OkfError::path(
            format!("unsafe OKF relative path `{path}`"),
            "okf-path-unsafe",
            path,
        ));
    }
    if std::path::Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        != Some("md")
    {
        return Err(OkfError::path(
            format!("OKF document path `{path}` must end in `.md`"),
            "okf-path-extension",
            path,
        ));
    }
    Ok(())
}

/// Validate an IRI-valued OKF frontmatter field.
///
/// [`purrdf_iri::BaseIri::parse`] is the workspace's shared "a valid RFC-3987 IRI that has a
/// scheme" primitive, and its [`diagnostic_code`](purrdf_iri::IriError::diagnostic_code) is
/// carried verbatim — so an OKF document's IRI failure groups with every other IRI failure in
/// this toolkit instead of spelling its own reason, exactly as the projection configuration
/// layer's own gate does.
pub(super) fn validate_absolute_iri(label: &str, value: &str) -> Result<(), OkfError> {
    purrdf_iri::BaseIri::parse(value)
        .map(|_| ())
        .map_err(|error| {
            OkfError::native(
                format!(
                    "{label} `{value}` must be an absolute IRI: {}: {error}",
                    error.diagnostic_code()
                ),
                error,
                |memory| {
                    Ok(Context::Iri {
                        label: memory.string(label)?,
                        value: memory.string(value)?,
                    })
                },
            )
        })
}

fn validate_join_base(label: &str, value: &str) -> Result<(), OkfError> {
    validate_absolute_iri(label, value)?;
    if !value.ends_with(['#', '/', ':']) {
        return Err(OkfError::new(format!(
            "{label} `{value}` must end in `#`, `/`, or `:` before local names are appended"
        )));
    }
    Ok(())
}

fn validate_profile_key(key: &str) -> Result<(), OkfError> {
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        return Err(OkfError::new("OKF frontmatter keys must not be empty"));
    };
    if !(first.is_ascii_alphabetic() || first == '_')
        || !chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
    {
        return Err(OkfError::new(format!(
            "unsafe OKF frontmatter key `{key}`; expected an ASCII identifier"
        )));
    }
    Ok(())
}

pub(super) fn minted_document_iri(config: &OkfConfig, path: &str) -> Result<String, OkfError> {
    let iri = format!(
        "{}{}",
        config.document_base_iri,
        percent::encode(path, percent::UNRESERVED_SLASH)
    );
    validate_absolute_iri("minted OKF document IRI", &iri)?;
    Ok(iri)
}

#[cfg(test)]
mod tests {
    use super::expand_decimal_exponent;

    #[test]
    fn exponent_form_expands_to_xsd_decimal_lexical_space() {
        assert_eq!(
            expand_decimal_exponent("1e-5").expect("small exponent"),
            "0.00001"
        );
        assert_eq!(
            expand_decimal_exponent("1.25E+20").expect("large exponent"),
            "125000000000000000000"
        );
        assert_eq!(
            expand_decimal_exponent("-1.25e-3").expect("signed exponent"),
            "-0.00125"
        );
    }
}
