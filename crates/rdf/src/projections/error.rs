// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use purrdf_lex::allocation::{
    Memory, Resident, Shared, StandardCause, StorageError, retain_standard_cause,
};
use purrdf_lex::json::{WriteError, record::DecodeError};
use std::fmt;
use std::sync::OnceLock;

use purrdf_hash::error::{ErrorValue, NativeError};

/// Stable category for a projection failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ProjectionErrorKind {
    /// A logical capacity or physical storage admission refused reconstruction.
    Storage,
    /// The source dictionary or row stream failed operationally.
    SourceRead,
    /// Mandatory configuration is absent, malformed, or contradictory.
    Configuration,
    /// A caller-supplied resource bound was exceeded.
    ResourceLimit,
    /// An artifact package or deterministic archive is invalid.
    Package,
    /// An RDF term is malformed or invalid in its structural position.
    Term,
    /// A carrier document is syntactically invalid.
    Syntax,
    /// Cross-record or semantic integrity validation failed.
    Integrity,
}

impl ProjectionErrorKind {
    /// Stable lowercase machine label for this category.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Storage => "storage",
            Self::SourceRead => "source-read",
            Self::Configuration => "configuration",
            Self::ResourceLimit => "resource-limit",
            Self::Package => "package",
            Self::Term => "term",
            Self::Syntax => "syntax",
            Self::Integrity => "integrity",
        }
    }
}

/// Typed hard failure from a graph or tabular projection.
#[derive(Debug, Clone)]
pub struct ProjectionError {
    kind: ProjectionErrorKind,
    message: OnceLock<String>,
    path: Option<String>,
    cause: Option<ProjectionCause>,
}

impl PartialEq for ProjectionError {
    fn eq(&self, other: &Self) -> bool {
        if self.kind != other.kind || self.path != other.path {
            return false;
        }
        if self.kind == ProjectionErrorKind::SourceRead {
            if let (Some(a), Some(b)) = (self.standard_source(), other.standard_source())
                && a.shares_owner(b)
            {
                return true;
            }
            // Source errors historically compared their presentation, category
            // and path. Explicit comparison may request that lazy presentation;
            // capture, cloning and structured inspection never do.
            return self.message() == other.message();
        }
        self.cause == other.cause && self.message() == other.message()
    }
}
impl Eq for ProjectionError {}

#[derive(Debug, PartialEq, Eq)]
enum InvalidInput {
    Csv(purrdf_core::csv::CsvError),
    CsvwJson {
        document: &'static str,
        cause: purrdf_lex::json::Error,
    },
    CsvwLanguage {
        tag: String,
        cause: purrdf_iri::langtag::LanguageTagError,
    },
    Xml {
        format: &'static str,
        cause: crate::nesting::XmlReadError,
    },
    Iri {
        field: String,
        value: String,
        cause: purrdf_iri::IriError,
    },
    Resolution {
        field: &'static str,
        base: String,
        reference: String,
        cause: purrdf_iri::IriError,
    },
    Language {
        tag: String,
        cause: purrdf_iri::langtag::LanguageTagError,
    },
}

impl fmt::Display for InvalidInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Iri {
                field,
                value,
                cause,
            } => {
                let code = cause.diagnostic_code();
                write!(f, "{field} must be an absolute IRI: {code}: ")?;
                if matches!(cause, purrdf_iri::IriError::NonAbsoluteBase(_)) {
                    write!(
                        f,
                        "`{value}` is a relative IRI reference. A \
                        projection configuration is not an RDF document and has no base of its own, so \
                        there is nothing to resolve it against: write the value in absolute form, with a \
                        scheme"
                    )
                } else {
                    cause.fmt(f)
                }
            }
            Self::CsvwJson { document, cause } => {
                write!(f, "invalid CSVW {document} JSON: {cause}")
            }
            Self::CsvwLanguage { tag, cause } => write!(
                f,
                "invalid CSVW @language `{tag}` ({}: {cause})",
                cause.diagnostic_code()
            ),
            Self::Csv(error) => match error.kind() {
                purrdf_core::csv::CsvErrorKind::NotUtf8 { .. } => {
                    write!(f, "CSVW table is not UTF-8: {error}")
                }
                purrdf_core::csv::CsvErrorKind::EmptyLineTerminator => {
                    f.write_str("CSVW line terminators must not be empty")
                }
                purrdf_core::csv::CsvErrorKind::UnterminatedQuote => {
                    f.write_str("CSVW table ends inside a quoted field")
                }
                _ => write!(f, "invalid CSVW table: {error}"),
            },
            Self::Resolution { field, cause, .. } => write!(f, "invalid {field}: {cause}"),
            Self::Language { tag, cause } => write!(f, "invalid language tag {tag:?}: {cause}"),
            Self::Xml { format, cause } => match cause {
                crate::nesting::XmlReadError::TooDeep { depth, .. } => write!(
                    f,
                    "{format} XML nests {depth} elements deep, past the parser limit"
                ),
                crate::nesting::XmlReadError::DeclarationsUnread => cause.fmt(f),
                crate::nesting::XmlReadError::Malformed(_) => {
                    write!(f, "parse {format} XML: {cause}")
                }
            },
        }
    }
}

impl std::error::Error for InvalidInput {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Iri { cause, .. } | Self::Resolution { cause, .. } => Some(cause),
            Self::Language { cause, .. } | Self::CsvwLanguage { cause, .. } => Some(cause),
            Self::CsvwJson { cause, .. } => Some(cause),
            Self::Xml { cause, .. } => Some(cause),
            Self::Csv(cause) => Some(cause),
        }
    }
}

impl purrdf_hash::error::StructuredError for InvalidInput {
    purrdf_hash::error_visit! {
        CsvwJson {document,cause} => "projection-csvw-json" {
            "document" => Code(document), "cause" => Cause(cause)
        },
        CsvwLanguage {tag,cause} => "projection-csvw-language" {
            "field" => Code("@language"), "tag" => Text(tag), "cause" => Cause(cause)
        },
        Csv(cause) => "projection-csv" { "cause" => Cause(cause) },
        Xml { format, cause } => "projection-xml" {
            "format" => Code(format), "cause" => Cause(cause)
        },
        Iri { field, value, cause } => "projection-invalid-iri" {
            "field" => Text(field), "value" => Text(value), "cause" => Cause(cause)
        },
        Resolution { field, base, reference, cause } => "projection-iri-resolution" {
            "field" => Code(field), "base" => Text(base),
            "reference" => Text(reference), "cause" => Cause(cause)
        },
        Language { tag, cause } => "projection-invalid-language" {
            "tag" => Text(tag), "cause" => Cause(cause)
        },
    }
}

/// The original native refusal, kept independently of its human-readable context.
#[derive(Debug, Clone)]
enum ProjectionCause {
    Storage(StorageError),
    Xsd(Box<purrdf_xsd::XsdError>),
    Ustar(crate::ustar::UstarError),
    Loss(Box<purrdf_core::LossSoundnessError>),
    Source(StandardCause),
    JsonRead(Shared<(String, DecodeError)>),
    JsonWrite(Shared<(String, WriteError)>),
    Diagnostic(Shared<purrdf_core::RdfDiagnostic>),
    Input(Shared<InvalidInput>),
}

impl PartialEq for ProjectionCause {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Storage(a), Self::Storage(b)) => a == b,
            (Self::Xsd(a), Self::Xsd(b)) => a == b,
            (Self::Ustar(a), Self::Ustar(b)) => a == b,
            (Self::Loss(a), Self::Loss(b)) => a == b,
            (Self::Source(a), Self::Source(b)) => a.shares_owner(b),
            (Self::JsonRead(a), Self::JsonRead(b)) => **a == **b,
            (Self::JsonWrite(a), Self::JsonWrite(b)) => **a == **b,
            (Self::Diagnostic(a), Self::Diagnostic(b)) => **a == **b,
            (Self::Input(a), Self::Input(b)) => **a == **b,
            _ => false,
        }
    }
}
impl Eq for ProjectionCause {}

impl ProjectionError {
    pub(crate) fn source_read(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        match retain_standard_cause(error) {
            Ok(source) => {
                let mut result = Self::new(ProjectionErrorKind::SourceRead, String::new());
                result.cause = Some(ProjectionCause::Source(source));
                result
            }
            Err(cause) => cause.into(),
        }
    }

    pub(crate) fn new(kind: ProjectionErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: OnceLock::from(message.into()),
            path: None,
            cause: None,
        }
    }

    fn retained(kind: ProjectionErrorKind, cause: ProjectionCause) -> Self {
        Self {
            kind,
            message: OnceLock::new(),
            path: None,
            cause: Some(cause),
        }
    }

    pub(super) fn csvw_json(document: &'static str, cause: purrdf_lex::json::Error) -> Self {
        Self::invalid_input(
            ProjectionErrorKind::Syntax,
            Ok(InvalidInput::CsvwJson { document, cause }),
        )
    }

    pub(super) fn csvw_language(tag: &str, cause: purrdf_iri::langtag::LanguageTagError) -> Self {
        Self::invalid_input(
            ProjectionErrorKind::Integrity,
            Memory::new(&mut Resident)
                .string(tag)
                .map(|tag| InvalidInput::CsvwLanguage { tag, cause }),
        )
    }

    pub(crate) fn csv_read(error: purrdf_core::csv::CsvError) -> Self {
        let kind = if matches!(
            error.kind(),
            purrdf_core::csv::CsvErrorKind::EmptyLineTerminator
        ) {
            ProjectionErrorKind::Configuration
        } else {
            ProjectionErrorKind::Syntax
        };
        Self::invalid_input(kind, Ok(InvalidInput::Csv(error)))
    }

    pub(crate) fn xml_read(format: &'static str, cause: crate::nesting::XmlReadError) -> Self {
        Self::invalid_input(
            ProjectionErrorKind::Syntax,
            Ok(InvalidInput::Xml { format, cause }),
        )
    }

    pub(crate) fn json_read(description: &str, error: DecodeError) -> Self {
        Self::json_cause(
            description,
            error,
            ProjectionErrorKind::Syntax,
            ProjectionCause::JsonRead,
        )
    }

    pub(crate) fn json_write(description: &str, error: WriteError) -> Self {
        match error {
            WriteError::Storage(cause) => cause.into(),
            WriteError::Bytes { .. } => Self::json_cause(
                description,
                error,
                ProjectionErrorKind::ResourceLimit,
                ProjectionCause::JsonWrite,
            ),
        }
    }

    fn json_cause<E>(
        description: &str,
        error: E,
        kind: ProjectionErrorKind,
        wrap: fn(Shared<(String, E)>) -> ProjectionCause,
    ) -> Self {
        let label = match Memory::new(&mut Resident).string(description) {
            Ok(label) => label,
            Err(cause) => return cause.into(),
        };
        match Shared::try_new((label, error)) {
            Ok(cause) => Self::retained(kind, wrap(cause)),
            Err(_) => StorageError::AllocationFailed.into(),
        }
    }

    fn invalid_input(kind: ProjectionErrorKind, input: Result<InvalidInput, StorageError>) -> Self {
        match input.and_then(|input| {
            let original = match &input {
                InvalidInput::CsvwJson { cause, .. } => cause.storage_error(),
                _ => None,
            };
            Shared::try_new(input).map_err(|_| original.unwrap_or(StorageError::AllocationFailed))
        }) {
            Ok(cause) => Self::retained(kind, ProjectionCause::Input(cause)),
            Err(error) => error.into(),
        }
    }

    pub(crate) fn invalid_iri(field: &str, value: &str, cause: purrdf_iri::IriError) -> Self {
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        Self::invalid_input(
            ProjectionErrorKind::Configuration,
            memory.string(field).and_then(|field| {
                Ok(InvalidInput::Iri {
                    field,
                    value: memory.string(value)?,
                    cause,
                })
            }),
        )
    }

    pub(super) fn resolution(
        kind: ProjectionErrorKind,
        field: &'static str,
        base: &str,
        reference: &str,
        cause: purrdf_iri::IriError,
    ) -> Self {
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        Self::invalid_input(
            kind,
            memory.string(base).and_then(|base| {
                Ok(InvalidInput::Resolution {
                    field,
                    base,
                    reference: memory.string(reference)?,
                    cause,
                })
            }),
        )
    }

    pub(crate) fn invalid_language(
        tag: &str,
        cause: purrdf_iri::langtag::LanguageTagError,
    ) -> Self {
        Self::invalid_input(
            ProjectionErrorKind::Term,
            Memory::new(&mut Resident)
                .string(tag)
                .map(|tag| InvalidInput::Language { tag, cause }),
        )
    }

    pub(crate) fn into_term(mut self) -> Self {
        if self.kind == ProjectionErrorKind::Configuration {
            self.kind = ProjectionErrorKind::Term;
        }
        self
    }

    pub(crate) fn into_integrity(mut self) -> Self {
        if self.kind != ProjectionErrorKind::Storage {
            self.kind = ProjectionErrorKind::Integrity;
        }
        self
    }

    pub(crate) fn configuration(message: impl Into<String>) -> Self {
        Self::new(ProjectionErrorKind::Configuration, message)
    }

    pub(crate) fn limit(message: impl Into<String>) -> Self {
        Self::new(ProjectionErrorKind::ResourceLimit, message)
    }

    pub(crate) fn package(message: impl Into<String>) -> Self {
        Self::new(ProjectionErrorKind::Package, message)
    }

    pub(crate) fn term(message: impl Into<String>) -> Self {
        Self::new(ProjectionErrorKind::Term, message)
    }

    pub(crate) fn syntax(message: impl Into<String>) -> Self {
        Self::new(ProjectionErrorKind::Syntax, message)
    }

    /// Construct a semantic/cross-record integrity failure.
    pub fn integrity(message: impl Into<String>) -> Self {
        Self::new(ProjectionErrorKind::Integrity, message)
    }

    /// Preserve a metadata facet's native value-space failure and existing context.
    pub(crate) fn csvw_facet(error: purrdf_xsd::XsdError) -> Self {
        let mut result = Self::integrity(format!("invalid CSVW datatype facet: {error}"));
        result.cause = Some(ProjectionCause::Xsd(Box::new(error)));
        result
    }

    fn native_cause(&self) -> Option<&(dyn NativeError + 'static)> {
        match &self.cause {
            Some(ProjectionCause::Storage(error)) => Some(error),
            Some(ProjectionCause::Xsd(error)) => Some(error.as_ref()),
            Some(ProjectionCause::Ustar(error)) => Some(error),
            Some(ProjectionCause::Loss(error)) => Some(error.as_ref()),
            Some(ProjectionCause::JsonRead(error)) => Some(&error.1),
            Some(ProjectionCause::JsonWrite(error)) => Some(&error.1),
            Some(ProjectionCause::Diagnostic(error)) => Some(&**error),
            Some(ProjectionCause::Input(error)) => Some(&**error),
            Some(ProjectionCause::Source(_)) => None,
            None => None,
        }
    }

    fn standard_source(&self) -> Option<&StandardCause> {
        match &self.cause {
            Some(ProjectionCause::Source(source)) => Some(source),
            _ => None,
        }
    }

    #[must_use]
    pub(crate) fn at_path<'a>(mut self, path: impl Into<std::borrow::Cow<'a, str>>) -> Self {
        self.path = Some(match path.into() {
            std::borrow::Cow::Owned(path) => path,
            std::borrow::Cow::Borrowed(path) => match Memory::new(&mut Resident).string(path) {
                Ok(owned) => owned,
                Err(_) if self.storage_error().is_some() => return self,
                Err(error) => return error.into(),
            },
        });
        self
    }

    /// Failure category.
    pub const fn kind(&self) -> ProjectionErrorKind {
        self.kind
    }

    /// Human-readable detail without the category/path decoration.
    pub fn message(&self) -> &str {
        if let Some(source) = self.standard_source() {
            return source.presentation();
        }
        self.message.get_or_init(|| match &self.cause {
            Some(ProjectionCause::Storage(cause)) => cause.to_string(),
            Some(ProjectionCause::JsonRead(error)) => format!("parse {}: {}", error.0, error.1),
            Some(ProjectionCause::JsonWrite(error)) => match error.1 {
                WriteError::Bytes { limit } => {
                    format!("{} exceeds the {limit}-byte artifact limit", error.0)
                }
                WriteError::Storage(cause) => cause.to_string(),
            },
            Some(ProjectionCause::Diagnostic(error)) => error.to_string(),
            Some(ProjectionCause::Input(error)) => error.to_string(),
            _ => unreachable!("ordinary projection constructors initialize their text"),
        })
    }

    fn inspection_message(&self) -> &str {
        match &self.cause {
            Some(ProjectionCause::Source(_)) => "dataset source read failed",
            Some(ProjectionCause::Storage(_)) => "native projection storage refused",
            Some(ProjectionCause::JsonRead(error)) => &error.0,
            Some(ProjectionCause::JsonWrite(error)) => &error.0,
            Some(ProjectionCause::Diagnostic(_)) => "RDF diagnostic",
            Some(ProjectionCause::Input(input)) => match &**input {
                InvalidInput::Iri { field, .. } => field,
                InvalidInput::Resolution { field, .. } => field,
                InvalidInput::Language { .. } => "language",
                InvalidInput::Xml { format, .. } => format,
                InvalidInput::Csv(_) => "CSVW table",
                InvalidInput::CsvwJson { document, .. } => document,
                InvalidInput::CsvwLanguage { .. } => "CSVW @language",
            },
            _ => self
                .message
                .get()
                .expect("ordinary projection constructors initialize their text"),
        }
    }

    /// Artifact or logical path associated with the failure, when known.
    pub fn path(&self) -> Option<&str> {
        self.path.as_deref()
    }

    /// The original logical capacity or physical storage failure, if present.
    pub fn storage_error(&self) -> Option<StorageError> {
        match &self.cause {
            Some(ProjectionCause::Storage(error)) => Some(*error),
            Some(ProjectionCause::JsonRead(error)) => error.1.storage_error(),
            Some(ProjectionCause::Diagnostic(error)) => error.storage_error(),
            Some(ProjectionCause::Input(error)) => match &**error {
                InvalidInput::CsvwJson { cause, .. } => cause.storage_error(),
                _ => None,
            },
            Some(
                ProjectionCause::Xsd(_)
                | ProjectionCause::Ustar(_)
                | ProjectionCause::Loss(_)
                | ProjectionCause::JsonWrite(_)
                | ProjectionCause::Source(_),
            )
            | None => None,
        }
    }
}

impl purrdf_hash::error::StructuredError for ProjectionError {
    purrdf_hash::error_visit! {
        @record self { kind, message, path, cause } => "rdf-projection" {
            "kind" => Code(self.kind.as_str()),
            "message" => Text(self.inspection_message()),
            "path" => Value(self.path.as_deref().map_or(ErrorValue::Absent, ErrorValue::Text)),
            "cause" => Value(self.native_cause().map_or(ErrorValue::Absent, |cause| ErrorValue::Cause(cause))),
            "source_type" => Value(self.standard_source().map_or(ErrorValue::Absent, |source| ErrorValue::Text(source.type_name()))),
        }
    }
}

impl fmt::Display for ProjectionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "projection {} error", self.kind.as_str())?;
        // The two dialect and quoting messages stand alone. The visitor
        // still reports the table URL for locating the rejected input.
        let standalone = matches!(&self.cause, Some(ProjectionCause::Input(input))
            if matches!(&**input, InvalidInput::Csv(error) if matches!(error.kind(),
                purrdf_core::csv::CsvErrorKind::EmptyLineTerminator | purrdf_core::csv::CsvErrorKind::UnterminatedQuote)));
        if let Some(path) = &self.path
            && !standalone
        {
            write!(f, " at `{path}`")?;
        }
        write!(f, ": {}", self.message())
    }
}

impl From<StorageError> for ProjectionError {
    fn from(error: StorageError) -> Self {
        // Capturing an original allocation refusal must not allocate a fallback
        // message. The existing infallible accessor formats it on first request.
        let mut result = Self::new(ProjectionErrorKind::Storage, String::new());
        result.message = OnceLock::new();
        result.cause = Some(ProjectionCause::Storage(error));
        result
    }
}

impl From<crate::ustar::UstarError> for ProjectionError {
    fn from(error: crate::ustar::UstarError) -> Self {
        let mut result = Self::package(error.to_string());
        result.cause = Some(ProjectionCause::Ustar(error));
        result
    }
}

impl From<purrdf_core::LossSoundnessError<&str>> for ProjectionError {
    fn from(error: purrdf_core::LossSoundnessError<&str>) -> Self {
        let mut result = Self::integrity(error.to_string());
        result.cause = Some(ProjectionCause::Loss(Box::new(error.into_owned())));
        result
    }
}

impl From<purrdf_core::RdfDiagnostic> for ProjectionError {
    fn from(error: purrdf_core::RdfDiagnostic) -> Self {
        if let Some(storage) = error.storage_error() {
            return storage.into();
        }
        match Shared::try_new(error) {
            Ok(error) => Self::retained(
                ProjectionErrorKind::Integrity,
                ProjectionCause::Diagnostic(error),
            ),
            Err(_) => StorageError::AllocationFailed.into(),
        }
    }
}

impl std::error::Error for ProjectionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        if let Some(source) = self.standard_source() {
            Some(source.error())
        } else {
            self.native_cause()
                .map(|cause| cause as &dyn std::error::Error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_causes_survive_without_capture_rendering_and_share_presentation() {
        use std::sync::Arc;
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicUsize, Ordering};

        // A valid DatasetView read error need not implement StructuredError.
        #[derive(Debug, Clone)]
        struct BackendRefusal {
            marker: u64,
            renders: Arc<AtomicUsize>,
            text: Arc<Mutex<String>>,
        }
        impl fmt::Display for BackendRefusal {
            fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.renders.fetch_add(1, Ordering::SeqCst);
                out.write_str(&self.text.lock().expect("fixture text is not poisoned"))
            }
        }
        impl std::error::Error for BackendRefusal {}

        let renders = Arc::new(AtomicUsize::new(0));
        let text = Arc::new(Mutex::new("source refused".to_owned()));
        let refusal = |marker| BackendRefusal {
            marker,
            renders: Arc::clone(&renders),
            text: Arc::clone(&text),
        };
        let original = ProjectionError::source_read(refusal(7)).at_path("rows.csv");
        let copy = original.clone();
        assert_eq!(original, copy, "shared source equality needs no rendering");
        let fields = purrdf_testkit::error_capture::Capture::read(&copy);
        assert!(matches!(
            fields.field("kind"),
            ErrorValue::Code("source-read")
        ));
        assert!(
            matches!(fields.field("source_type"), ErrorValue::Text(name) if name == std::any::type_name::<BackendRefusal>())
        );
        let source = std::error::Error::source(&copy).expect("original standard error");
        assert_eq!(
            source
                .downcast_ref::<BackendRefusal>()
                .expect("concrete backend error")
                .marker,
            7
        );
        assert_eq!(
            renders.load(Ordering::SeqCst),
            0,
            "capture, clone, equality fast path and inspection do not render"
        );

        let independent = ProjectionError::source_read(refusal(99)).at_path("rows.csv");
        assert_eq!(
            original, independent,
            "legacy equality compares source text, category and path"
        );
        assert_eq!(renders.load(Ordering::SeqCst), 2);
        "changed later".clone_into(&mut text.lock().expect("fixture text is not poisoned"));
        assert_eq!(
            copy.message(),
            "source refused",
            "clones share the first presentation snapshot"
        );
        assert_eq!(original.message(), copy.message());
        assert_eq!(renders.load(Ordering::SeqCst), 2);
        let later = ProjectionError::source_read(refusal(101)).at_path("rows.csv");
        assert_ne!(copy, later);
        assert_eq!(renders.load(Ordering::SeqCst), 3);
        drop(original);
        assert_eq!(
            std::error::Error::source(&copy)
                .expect("retained source")
                .downcast_ref::<BackendRefusal>()
                .expect("concrete source survives producer")
                .marker,
            7
        );
        assert_eq!(
            copy.to_string(),
            "projection source-read error at `rows.csv`: source refused"
        );
        assert_eq!(renders.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn storage_causes_survive_projection_and_rdf_diagnostic_boundaries() {
        use purrdf_lex::allocation::{CapacityError, CapacitySpace, StorageError};
        for cause in [
            StorageError::Capacity(CapacityError::new(
                CapacitySpace::LocalTerms,
                u128::from(u32::MAX) + 1,
                u128::from(u32::MAX),
            )),
            StorageError::AllocationFailed,
        ] {
            let direct = ProjectionError::from(cause).at_path("rows.csv");
            let diagnostic = ProjectionError::from(purrdf_core::RdfDiagnostic::from(cause));
            assert_eq!(direct.kind(), ProjectionErrorKind::Storage);
            assert_eq!(direct.storage_error(), Some(cause));
            assert_eq!(diagnostic.storage_error(), Some(cause));
            assert_eq!(direct.path(), Some("rows.csv"));
            assert_eq!(
                std::error::Error::source(&direct)
                    .unwrap()
                    .downcast_ref::<StorageError>(),
                Some(&cause)
            );
            let inspected = purrdf_testkit::error_capture::Capture::read(&direct);
            assert!(matches!(
                inspected.field("kind"),
                ErrorValue::Code("storage")
            ));
            let expected = purrdf_testkit::error_capture::Capture::read(&cause);
            assert_eq!(inspected.child("cause").code, expected.code);
            assert!(matches!(
                inspected.field("message"),
                ErrorValue::Text("native projection storage refused")
            ));
            assert_eq!(direct.message(), cause.to_string());
            let presented = purrdf_testkit::error_capture::Capture::read(&direct);
            assert!(
                matches!(
                    presented.field("message"),
                    ErrorValue::Text("native projection storage refused")
                ),
                "inspection is independent of presentation cache state"
            );
        }
    }

    #[test]
    fn display_includes_stable_category_and_path() {
        let error = ProjectionError::syntax("bad row").at_path("nodes.csv:2");
        assert_eq!(error.kind(), ProjectionErrorKind::Syntax);
        assert_eq!(error.message(), "bad row");
        assert_eq!(error.path(), Some("nodes.csv:2"));
        assert_eq!(
            error.to_string(),
            "projection syntax error at `nodes.csv:2`: bad row"
        );
    }

    #[test]
    fn integrity_constructor_is_typed() {
        assert_eq!(
            ProjectionError::integrity("dangling edge").kind(),
            ProjectionErrorKind::Integrity
        );
    }
}
