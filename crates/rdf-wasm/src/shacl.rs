// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! SHACL validation → SARIF 2.1.0, and the prepared-shapes-product codec, for the
//! wasm/JS surface.
//!
//! A thin shim over the wasm-clean SHACL engine and its SARIF reporting
//! boundary: validate a data graph (N-Triples) against a shapes graph (Turtle)
//! and return a SARIF 2.1.0 JSON string that editors and CI dashboards consume.
//!
//! # Validating a CHANGE rather than a graph
//!
//! `shaclValidateChangesToSarif` is the incremental twin: hand it both halves of
//! a delta — the rows joining the data graph and the rows leaving it — and the
//! engine expands the change into the focus nodes it can move and re-validates
//! exactly those. A browser host that edits a graph as the user types asks *what
//! did my last change break?* and pays for the change rather than for the graph.
//!
//! It returns a [`ShaclChangeValidation`] rather than a bare string, because the
//! log alone cannot say which question it answered: a bounded run reports about
//! the affected focus nodes, while a shapes graph whose constraints read through
//! SPARQL query text has no bounded footprint and falls back to validating the
//! whole mutated graph. The fallback is not optional — a short expansion and a
//! clean bill of health are indistinguishable in a report.
//!
//! # Prepared products, and why a refusal is a CLASS here rather than a message
//!
//! `shaclPackProduct` compiles a shapes graph once into a digest-chained product a
//! host can cache in IndexedDB, ship over the wire, or hold across a page load;
//! `shaclProductValidateToSarif` restores it instead of re-parsing. Those bytes are
//! UNTRUSTED when they come back — nothing in them is evidence of their own
//! provenance — so restoring one is an admission, and the codec refuses on a closed
//! set of named dimensions rather than one opaque error.
//!
//! `shaclProductValidateToSarifRebuild` is the forward-compatibility path:
//! `shaclProductValidateToSarif` refuses a product whose stage id this guest does
//! not know with `dimension === "stage-id"`, and rebuilding re-derives the
//! preparation from the shapes dataset the product carries instead of admitting
//! its memo — no RDF text is parsed and no file is read.
//!
//! Carrying that across the JS boundary as a `JsError` would delete it. The label
//! would survive only as a prefix of the message string, and the codec's own
//! documentation says matching on message text is not supported, so every JS
//! consumer would end up doing the thing the typed boundary exists to prevent. So
//! the four product functions reject with a [`ShaclProductRefusal`] — a class with a
//! `dimension` getter carrying the pinned kebab-case label, and a `message` getter
//! carrying the prose without it. `catch (e) { if (e.dimension === "stage-id") … }`
//! is the branch, and it is a field read rather than a substring search.
//!
//! Like every other wasm-bindgen class in this package, a caught
//! [`ShaclProductRefusal`] owns wasm memory and is released with `e.free()`.

use wasm_bindgen::prelude::*;

use purrdf_core::xsd_regex::xpath::Profile;
use purrdf_shapes::ShaclProfile;
use purrdf_shapes::recursion::RecursionOptions;
use purrdf_validate::{
    SelectedProductError, ShapesError, ShapesProductRefusal, XPathValidationError,
};

use crate::operation::{JobError, JobOutcome, SHACL_CODE};

// ---------------------------------------------------------------------------
// The shapes graph's owl:imports
// ---------------------------------------------------------------------------

/// A shapes graph's `owl:imports` closure is not in hand, or the import table cannot be
/// used — the one refusal every shapes-graph entry point raises, on every PurRDF host
/// alike.
///
/// Every function that takes a Turtle shapes graph takes the caller's import table as two
/// trailing parallel arrays, `importIris` and `importDocuments` — entry `i` declares that
/// the ontology IRI `importIris[i]` names the Turtle document `importDocuments[i]`, parsed
/// with that IRI as its base; the same convention `entailCertainAnswers` uses. Omitted,
/// the table is empty, and the rule still applies. An `owl:imports` is an import only on
/// the shapes graph's own IRI (`shapesBase`, or the document's own `@base`), on an
/// `owl:Ontology` header, on a `sh:ShapesGraph` (`sh:RulesGraph` and subclasses included),
/// or on a node naming one of those as its `owl:versionIRI`; on any other node — one that is
/// only a `sh:DataGraph` among them — it is data. An import is resolved by a table entry, by
/// `shapesBase` (or the document's own `@base`) naming the imported document, or by the
/// closure declaring it (`<X> a owl:Ontology`, `<X> a sh:ShapesGraph`, or an ontology whose
/// `owl:versionIRI` is `<X>`). Anything
/// else rejects with this class rather than validating a smaller shapes graph than the one
/// named. PurRDF fetches nothing.
///
/// `kind` is the matchable half — `unresolved-import`, `unreached-import` (a table entry
/// neither an import nor a data-graph link names), `incompatible-import-versions` (the
/// closure holds two versions of one series, or a graph another declares
/// `owl:incompatibleWith`, SHACL 1.2 Core sections 1.3 and 6.1), `invalid-import` (a key that is not an
/// absolute IRI, a key named twice, or a document that is not Turtle),
/// `unresolved-shapes-graph-link` (the data graph links a graph with `sh:shapesGraph`,
/// SHACL 1.2 Core section 6.4, that nothing in hand resolves — pass it in the import
/// table), `unheld-shapes-graph-link` (a prepared product does not hold a graph the data
/// graph links) or `invalid-shapes-graph-link` (a data-graph `sh:shapesGraph` value that
/// is not an IRI) — and `iris` the IRIs (or values) it names. `message` is
/// prose; do not match on it. Like every other wasm-bindgen class in this package, a
/// caught instance owns wasm memory and is released with `e.free()`.
#[wasm_bindgen]
#[derive(Debug, Clone)]
pub struct ShaclImportError {
    /// Shared owner of the original native error and its inspection protocol.
    native: JobError,
    /// The engine's kebab-case kind label.
    kind: String,
    /// The IRIs the refusal names.
    iris: Vec<String>,
    /// The engine's own rendering.
    message: String,
}

#[wasm_bindgen]
impl ShaclImportError {
    /// The retained original error's typed native field owner.
    #[wasm_bindgen(getter, js_name = nativeCause)]
    pub fn native_cause(&self) -> Result<Option<JsValue>, JsError> {
        self.native.native_cause()
    }

    /// Deterministic native fields, including original import-key or text causes.
    #[wasm_bindgen(getter, js_name = nativeCauseJson)]
    pub fn native_cause_json(&self) -> Result<Option<String>, JsError> {
        self.native.native_cause_json()
    }

    /// `unresolved-import`, `unreached-import`, `incompatible-import-versions`,
    /// `invalid-import`, `unresolved-shapes-graph-link`, `unheld-shapes-graph-link` or
    /// `invalid-shapes-graph-link`.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn kind(&self) -> String {
        self.kind.clone()
    }

    /// The IRIs the refusal names.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn iris(&self) -> Vec<String> {
        self.iris.clone()
    }

    /// The engine's explanation, naming the remedy.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn message(&self) -> String {
        self.message.clone()
    }

    /// The engine's own rendering, which leads with the kind label.
    #[wasm_bindgen(js_name = toString)]
    #[must_use]
    pub fn to_js_string(&self) -> String {
        self.message.clone()
    }
}

impl ShaclImportError {
    /// Retain the specialized import projection only after native cause capture.
    pub(crate) fn capture(
        error: &purrdf_validate::ShapesImportError,
    ) -> Result<Self, purrdf_core::RdfDiagnostic> {
        let diagnostic =
            purrdf_validate::native_error::diagnostic("shapes-import-refused", error.clone(), None);
        if diagnostic.storage_error().is_some() {
            return Err(diagnostic);
        }
        Ok(Self {
            native: JobError::diagnostic_message(diagnostic),
            kind: error.kind().to_owned(),
            iris: error.iris().into_iter().map(ToOwned::to_owned).collect(),
            message: error.to_string(),
        })
    }

    fn rejection(error: &purrdf_validate::ShapesImportError) -> JsValue {
        Self::capture(error).map_or_else(crate::operation::diagnostic_to_js, Into::into)
    }
}

/// Reject with the shapes-graph error's JS form: a [`ShaclImportError`] for the import
/// refusal, the original diagnostic for storage refusal, and a plain `Error` carrying
/// [`shapes_error_message`] for anything else.
fn shapes_rejection(error: ShapesError) -> JsValue {
    match error {
        ShapesError::ProfileRequest(cause) => {
            let message = format!("shaclProfile {cause}");
            let mut diagnostic =
                purrdf_validate::native_error::diagnostic("shacl-profile-request", cause, None);
            if diagnostic.storage_error().is_none() {
                diagnostic.message = message;
            }
            crate::operation::native_diagnostic_to_js_with_message(diagnostic)
        }
        ShapesError::ImportArrays(cause) => {
            let diagnostic = purrdf_validate::native_error::diagnostic(
                "import-array-refused",
                cause,
                cause.storage_error(),
            );
            crate::operation::native_diagnostic_to_js_with_message(diagnostic)
        }
        ShapesError::ScopeBinding(cause) => {
            let diagnostic =
                purrdf_validate::native_error::diagnostic("scope-binding-refused", cause, None);
            crate::operation::native_diagnostic_to_js_with_message(diagnostic)
        }
        ShapesError::Processor(cause) => {
            let diagnostic =
                purrdf_validate::native_error::diagnostic("shapes-refused", cause, None);
            crate::operation::native_diagnostic_to_js_with_message(diagnostic)
        }
        ShapesError::Conformance(cause) => {
            let diagnostic =
                purrdf_validate::native_error::diagnostic("shapes-refused", cause, None);
            crate::operation::native_diagnostic_to_js_with_message(diagnostic)
        }
        ShapesError::RuleExecution(error) => {
            let receipt = purrdf_validate::query::rule_execution_receipt_json(&error.coordinates);
            let rejection = match error.into_cause() {
                purrdf_shapes::rules::RulesError::Shapes(cause) => shapes_rejection(cause),
                cause => crate::operation::native_diagnostic_to_js_with_message(
                    purrdf_validate::native_error::diagnostic(SHACL_CODE, cause, None),
                ),
            };
            crate::operation::attach_execution_receipt(rejection, &receipt)
        }
        ShapesError::Imports(error) => ShaclImportError::rejection(&error),
        ShapesError::Storage(error) => crate::operation::diagnostic_to_js(error.into()),
        other => crate::operation::native_diagnostic_to_js_with_message(
            purrdf_validate::native_error::diagnostic(SHACL_CODE, other, None),
        ),
    }
}

/// The words a shapes-graph error other than the import refusal rejects with, on the
/// synchronous and the asynchronous lane alike.
#[cfg(test)]
pub(crate) fn shapes_error_message(error: &ShapesError) -> String {
    match error {
        ShapesError::ScopeBinding(error) => error.to_string(),
        ShapesError::ImportArrays(error) => error.to_string(),
        ShapesError::Canonical(error) => error.to_string(),
        ShapesError::RuleExecution(error) => error.to_string(),
        ShapesError::Storage(error) => purrdf_core::RdfDiagnostic::from(*error).to_string(),
        ShapesError::Imports(error) => error.to_string(),
        ShapesError::Recursion(refusal) => refusal.to_string(),
        ShapesError::Preparation(refusal) => refusal.to_string(),
        ShapesError::Invalid(message) => message.clone(),
        ShapesError::Processor(failure) => failure.to_string(),
        ShapesError::ShaclJs(refusal) => refusal.message().to_owned(),
        ShapesError::IllFormed(refusal) => refusal.to_string(),
        ShapesError::Prebinding(violation) => violation.to_string(),
        ShapesError::UnsupportedTarget(refusal) => refusal.message().to_owned(),
        ShapesError::SparqlTargetDisagreement(refusal) => refusal.to_string(),
        other => other.to_string(),
    }
}

/// A SHACL refusal an asynchronous job keeps as the class its synchronous twin throws,
/// rather than flattening it into a message.
#[derive(Debug, Clone)]
pub(crate) enum ShaclRefusal {
    /// A prepared product's refusal.
    Product(ShaclProductRefusal),
    /// The shapes graph's `owl:imports` closure is not in hand, or the import table
    /// cannot be used.
    Import(ShaclImportError),
    Execution(Box<Self>, String),
    Canonical(Box<Self>, String),
}

impl ShaclRefusal {
    pub(crate) fn canonicalization_json(&self) -> Option<&str> {
        match self {
            Self::Canonical(_, receipts) => Some(receipts),
            Self::Execution(inner, _) => inner.canonicalization_json(),
            _ => None,
        }
    }

    pub(crate) fn execution_receipt(&self) -> Option<&str> {
        match self {
            Self::Execution(_, receipt) => Some(receipt),
            Self::Canonical(inner, _) => inner.execution_receipt(),
            _ => None,
        }
    }
    pub(crate) fn into_cause(self) -> Self {
        match self {
            Self::Execution(inner, _) | Self::Canonical(inner, _) => inner.into_cause(),
            other => other,
        }
    }

    /// The stable code the job's failure is reported under: a product refusal's own
    /// native XPath resource code when it carries one, `fallback` otherwise.
    pub(crate) fn code<'a>(&'a self, fallback: &'a str) -> &'a str {
        match self {
            Self::Execution(inner, _) | Self::Canonical(inner, _) => inner.code(fallback),
            Self::Product(ShaclProductRefusal {
                code: Some(code), ..
            }) => code,
            Self::Product(_) | Self::Import(_) => fallback,
        }
    }

    /// The refusal's message, as its class's `toString()` spells it.
    pub(crate) fn to_js_string(&self) -> String {
        match self {
            Self::Execution(inner, _) | Self::Canonical(inner, _) => inner.to_js_string(),
            Self::Product(refusal) => refusal.to_js_string(),
            Self::Import(error) => error.to_js_string(),
        }
    }
}

/// The caller's two import arrays as the boundary's import table, with the length
/// agreement [`crate::entail::import_pairs`] enforces for every host table.
fn shapes_import_pairs<'a>(
    iris: &'a [String],
    documents: &'a [String],
) -> Result<Vec<(&'a str, &'a str)>, ShapesError> {
    crate::entail::import_pairs(iris, documents).map_err(ShapesError::from)
}

/// Validate `data_nt` against `shapes_ttl` and render the report to SARIF 2.1.0.
///
/// Returns the plain Rust [`ShapesError`] (NOT a `JsValue`) so it is unit-testable on
/// the native build — constructing a JS error calls a wasm-only import that panics
/// off wasm. The `#[wasm_bindgen]` wrapper maps it through [`shapes_rejection`].
///
/// `conformance_disallows` is the request's conformance-disallow set as severity
/// IRIs; `None` is SHACL's default set, and an empty list or a non-IRI is an error.
///
/// The native tests' spelling of [`validate_to_sarif_with_options_impl`] with every
/// validation option at its default.
#[cfg(test)]
pub(crate) fn validate_to_sarif_impl(
    shapes_ttl: &str,
    shapes_base: Option<&str>,
    data_nt: &str,
    conformance_disallows: Option<&[String]>,
    import_iris: &[String],
    import_documents: &[String],
    shapes_graph: Option<&str>,
) -> Result<String, ShapesError> {
    validate_to_sarif_with_options_impl(
        shapes_ttl,
        shapes_base,
        data_nt,
        conformance_disallows,
        import_iris,
        import_documents,
        shapes_graph,
        false,
        None,
        None,
        None,
    )
    .map_err(|error| match error {
        XPathValidationError::Shapes(error) => error,
        other => ShapesError::Invalid(other.to_string()),
    })
}

/// Validate `data_nt` against `shapes_ttl` and render the report to SARIF 2.1.0, with
/// SHACL 1.2 Core §6.3's `subClassOfInShapesGraph` set as `subclass_of_in_shapes_graph`.
///
/// Returns the plain Rust [`ShapesError`] (NOT a `JsValue`) so it is unit-testable on
/// the native build; the `#[wasm_bindgen]` wrapper maps it through [`shapes_rejection`].
/// `conformance_disallows` is the request's conformance-disallow set as severity IRIs;
/// `None` is SHACL's default set, and an empty list or a non-IRI is an error.
///
/// `profile` is the dated XPath law the request selected, or `None` for the
/// compatibility regular expressions. `shacl_profile` is the exact dated SHACL law, or
/// `None` for the compatibility law.
#[allow(clippy::too_many_arguments)] // one argument per request input, as the JS signature
#[allow(clippy::fn_params_excessive_bools)] // one argument per request input
pub(crate) fn validate_to_sarif_with_options_impl(
    shapes_ttl: &str,
    shapes_base: Option<&str>,
    data_nt: &str,
    conformance_disallows: Option<&[String]>,
    import_iris: &[String],
    import_documents: &[String],
    shapes_graph: Option<&str>,
    subclass_of_in_shapes_graph: bool,
    profile: Option<Profile>,
    shacl_profile: Option<ShaclProfile>,
    recursion: Option<RecursionOptions>,
) -> Result<String, XPathValidationError> {
    let imports = shapes_import_pairs(import_iris, import_documents)?;
    let mut base_options = purrdf_validate::ValidationOptions::default()
        .with_subclass_of_in_shapes_graph(subclass_of_in_shapes_graph);
    if let Some(law) = shacl_profile {
        base_options = base_options.with_profile(law);
    }
    if let Some(recursion) = recursion {
        base_options = base_options.with_recursion(recursion);
    }
    let validation = match conformance_disallows {
        None => base_options,
        Some(iris) => base_options.with_conformance_disallows(
            purrdf_validate::ConformanceDisallows::from_iris(iris).map_err(ShapesError::from)?,
        ),
    };
    purrdf_validate::validate_to_sarif_string_with_xpath_regex(
        shapes_ttl,
        shapes_base,
        shapes_graph,
        data_nt,
        &purrdf_validate::SarifOptions {
            validation,
            ..purrdf_validate::SarifOptions::default()
        },
        &imports,
        profile,
    )
}

/// The outcome of `shaclValidateChangesToSarif`: the SARIF log, and the SCOPE that
/// log describes.
///
/// Two facts rather than one, because a report alone cannot say which question it
/// answered. `bounded === true` means the log covers the focus nodes the change
/// could move — for those nodes it is identical, results and ordering alike, to a
/// full validation of the mutated graph — and is silent about a pre-existing
/// violation the change cannot reach, so an empty log means *this change
/// introduced no violation*. `bounded === false` means the shapes graph reads
/// through SPARQL query text, no bounded footprint exists for it, the call fell
/// back to a FULL validation of the mutated graph, and an empty log means *the
/// graph conforms*. The weaker reading is the dangerous one, so it is stated
/// rather than left to be assumed.
///
/// Like every other wasm-bindgen class in this package, this owns wasm memory and
/// is released with `.free()`.
#[wasm_bindgen]
#[derive(Debug)]
pub struct ShaclChangeValidation {
    /// The SARIF 2.1.0 log, rendered once here rather than on each read.
    sarif: String,
    /// Which question `sarif` answered, carried as the engine's own two-armed
    /// answer rather than re-spelled as a pair of nullable fields — a pair admits
    /// a fourth state the engine cannot produce.
    scope: purrdf_validate::ChangeScope,
}

impl ShaclChangeValidation {
    /// The log and the scope it describes, as the synchronous entry and its
    /// asynchronous twin both build it.
    pub(crate) const fn new(sarif: String, scope: purrdf_validate::ChangeScope) -> Self {
        Self { sarif, scope }
    }
}

#[wasm_bindgen]
impl ShaclChangeValidation {
    /// The SARIF 2.1.0 JSON log. See `bounded` for what it describes.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn sarif(&self) -> String {
        self.sarif.clone()
    }

    /// Whether the change's footprint could be bounded.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn bounded(&self) -> bool {
        self.scope.is_bounded()
    }

    /// How many focus nodes the change was expanded into, or `undefined` when the
    /// footprint could not be bounded and the whole graph was validated.
    ///
    /// `undefined` rather than the graph's node count on the fallback path: "every
    /// focus node in the graph" and a number are different statements, and
    /// collapsing them would make a fallback indistinguishable from a large
    /// bounded expansion.
    #[wasm_bindgen(getter = focusNodes)]
    #[must_use]
    pub fn focus_nodes(&self) -> Option<usize> {
        self.scope.focus_nodes()
    }

    /// Which construct made this shapes graph's change footprint unbounded, or
    /// `undefined` when it was bounded.
    ///
    /// Actionable rather than decorative: it names what to change to get
    /// incremental validation back.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn reason(&self) -> Option<String> {
        self.scope.reason().map(ToOwned::to_owned)
    }
}

/// Validate a CHANGE to `data_nt` against `shapes_ttl`, returning the SARIF log
/// beside the scope it describes. Native-testable core.
///
/// Returns a plain `String` error (NOT a `JsError`) for the reason
/// [`validate_to_sarif_impl`] does, and the engine's own `ChangeScope` rather than
/// the guest class, so the loop is exercisable off wasm.
///
/// `profile` is the dated XPath law the request selected, or `None` for the
/// compatibility regular expressions.
#[allow(
    clippy::too_many_arguments,
    reason = "each parameter is a distinct, independently-named input at the wasm boundary"
)]
pub(crate) fn validate_changes_to_sarif_impl(
    shapes_ttl: &str,
    shapes_base: Option<&str>,
    data_nt: &str,
    added_nt: Option<&str>,
    removed_nt: Option<&str>,
    import_iris: &[String],
    import_documents: &[String],
    shapes_graph: Option<&str>,
    profile: Option<Profile>,
    recursion: Option<RecursionOptions>,
) -> Result<(String, purrdf_validate::ChangeScope), XPathValidationError> {
    let imports = shapes_import_pairs(import_iris, import_documents)?;
    let mut options = purrdf_validate::SarifOptions::default();
    if let Some(recursion) = recursion {
        options.validation = options.validation.with_recursion(recursion);
    }
    purrdf_validate::validate_changes_to_sarif_string_with_xpath_regex(
        shapes_ttl,
        shapes_base,
        shapes_graph,
        data_nt,
        added_nt,
        removed_nt,
        &options,
        &imports,
        profile,
    )
}

/// Entail `data_nt` under `shapes_ttl` and render the MATERIALIZED dataset (base
/// graph plus every SHACL-AF `sh:rule` inference) to canonical N-Triples.
///
/// The entailment twin of [`validate_to_sarif_impl`]: returns the plain Rust
/// [`ShapesError`] so it is unit-testable on the native build; the
/// `#[wasm_bindgen]` wrapper maps it through [`shapes_rejection`].
///
/// `profile` is the dated XPath law the request selected, or `None` for the
/// compatibility regular expressions.
#[allow(clippy::too_many_arguments)] // one argument per request input, and the law
pub(crate) fn entail_to_ntriples_impl(
    shapes_ttl: &str,
    shapes_base: Option<&str>,
    data_nt: &str,
    import_iris: &[String],
    import_documents: &[String],
    shapes_graph: Option<&str>,
    limits: purrdf_validate::RuleLimits,
    profile: Option<Profile>,
    coordinates: purrdf_validate::query::CoordinateInputs,
    control: &mut purrdf_core::CanonicalizationControl<'_>,
) -> Result<purrdf_validate::EntailOutcome, XPathValidationError> {
    let imports = shapes_import_pairs(import_iris, import_documents)?;
    purrdf_validate::entail_to_ntriples_with_coordinates(
        &purrdf_validate::EntailRequest {
            shapes_ttl,
            shapes_base,
            shapes_graph,
            data_nt,
            imports: &imports,
            max_term_generating_rounds: limits.max_term_generating_rounds,
            max_generated_terms: limits.max_generated_terms,
            max_stored_facts: limits.max_stored_facts,
            max_join_steps: limits.max_join_steps,
            host: purrdf_validate::RulesHost::Wasm,
        },
        profile,
        coordinates,
        control,
    )
}

/// The outcome of `shaclEntail`: the materialized dataset and the shapes graph's
/// mandatory diagnostics.
///
/// Like every other wasm-bindgen class in this package, this owns wasm memory and is
/// released with `.free()`.
#[wasm_bindgen]
#[derive(Debug)]
pub struct ShaclEntailment {
    coordinates: purrdf_shapes::RuleCoordinates,
    /// The materialized dataset as N-Triples.
    ntriples: purrdf_core::Canonicalized,
    canonicalization_json: String,
    /// The mandatory diagnostics.
    diagnostics: Vec<ShaclDiagnostic>,
}

impl From<purrdf_validate::EntailOutcome> for ShaclEntailment {
    fn from(outcome: purrdf_validate::EntailOutcome) -> Self {
        Self {
            coordinates: outcome.coordinates,
            diagnostics: diagnostic_values(&outcome.diagnostics),
            ntriples: outcome.ntriples,
            canonicalization_json: "[]".to_owned(),
        }
    }
}

#[wasm_bindgen]
impl ShaclEntailment {
    /// Ordered per-run canonical-search evidence with exact decimal-string counters.
    #[wasm_bindgen(getter, js_name = canonicalizationJson)]
    #[must_use]
    pub fn canonicalization_json(&self) -> String {
        self.canonicalization_json.clone()
    }

    /// The exact native rule execution transcript, including sampled defaults.
    #[wasm_bindgen(getter, js_name = executionReceiptJson)]
    #[must_use]
    pub fn execution_receipt_json(&self) -> String {
        purrdf_validate::query::rule_execution_receipt_json(&self.coordinates)
    }

    /// The MATERIALIZED dataset — the base graph plus every inferred triple — as canonical
    /// N-Triples.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn ntriples(&self) -> String {
        self.ntriples.nquads().to_owned()
    }

    /// The shapes graph's mandatory diagnostics, one `{ rule, shape }` per shape with an
    /// empty `sh:in` or `sh:xone` list, which every run reports.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn diagnostics(&self) -> Vec<ShaclDiagnostic> {
        self.diagnostics.clone()
    }
}

// ---------------------------------------------------------------------------
// Shapes-graph tools: rules, node expressions, lint
// ---------------------------------------------------------------------------

/// The outcome of `shaclApplyRules`: the inference graph, and its proof when one was
/// asked for.
///
/// Like every other wasm-bindgen class in this package, this owns wasm memory and is
/// released with `.free()`.
#[wasm_bindgen]
#[derive(Debug)]
pub struct ShaclRulesInference {
    coordinates: purrdf_shapes::RuleCoordinates,
    /// The inference graph as N-Triples.
    inferred: String,
    /// The proof text, when `explain` was set.
    proof: Option<String>,
    /// The mandatory diagnostics.
    diagnostics: Vec<ShaclDiagnostic>,
}

#[wasm_bindgen]
impl ShaclRulesInference {
    /// The native rule execution transcript, independent of proof selection.
    #[wasm_bindgen(getter, js_name = executionReceiptJson)]
    #[must_use]
    pub fn execution_receipt_json(&self) -> String {
        purrdf_validate::query::rule_execution_receipt_json(&self.coordinates)
    }

    /// The INFERENCE GRAPH — the inferred triples only, never the data graph — as
    /// N-Triples 1.2, one triple per line, in canonical order.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn inferred(&self) -> String {
        self.inferred.clone()
    }

    /// The proof of every inferred triple, or `undefined` when `explain` was not set:
    /// `derived S P O .`, then `  rule R` and one `  premise S P O .` per fact the rule's
    /// body matched, or `  data-block` for a SPARQL 1.2 RL data-block triple.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn proof(&self) -> Option<String> {
        self.proof.clone()
    }

    /// The shapes graph's mandatory diagnostics, one `{ rule, shape }` per shape with an
    /// empty `sh:in` or `sh:xone` list, which every run reports; empty for an `srl` rule
    /// set, which has no shapes graph.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn diagnostics(&self) -> Vec<ShaclDiagnostic> {
        self.diagnostics.clone()
    }
}

/// Run a rule set over `data_nt`. Native-testable core of [`shacl_apply_rules`]; the
/// plain Rust [`ShapesError`] for the reason `validate_to_sarif_impl` gives.
impl From<purrdf_validate::RulesOutcome> for ShaclRulesInference {
    fn from(outcome: purrdf_validate::RulesOutcome) -> Self {
        Self {
            coordinates: outcome.coordinates,
            diagnostics: diagnostic_values(&outcome.diagnostics),
            inferred: outcome.inferred_ntriples,
            proof: outcome.proof,
        }
    }
}

/// Run a rule set over a data graph. Native-testable core of [`shacl_apply_rules`]: the
/// work is [`purrdf_validate::apply_rules_to_ntriples_with_coordinates`].
///
/// `profile` is the dated XPath law the request selected, or `None` for the
/// compatibility regular expressions.
pub(crate) fn apply_rules_impl(
    request: &purrdf_validate::RulesRequest<'_>,
    profile: Option<Profile>,
    coordinates: purrdf_validate::query::CoordinateInputs,
) -> Result<purrdf_validate::RulesOutcome, XPathValidationError> {
    purrdf_validate::apply_rules_to_ntriples_with_coordinates(request, profile, coordinates)
}

/// The outcome of `shaclCheckRules`: a SPARQL 1.2 RL rule set that passed every check
/// its level asks for.
///
/// Like every other wasm-bindgen class in this package, this owns wasm memory and is
/// released with `.free()`.
#[wasm_bindgen]
#[derive(Debug)]
pub struct ShaclRulesCheck {
    /// The checked rule set.
    checked: purrdf_validate::CheckedRuleSet,
}

#[wasm_bindgen]
impl ShaclRulesCheck {
    /// The level the rule set passed: `"syntax"`, `"well-formed"` or `"stratified"`.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn level(&self) -> String {
        self.checked.level().name().to_owned()
    }

    /// Every rule of the combined rule set — the rule set's own, then every imported
    /// rule — described by its IRI or by where it is written.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn rules(&self) -> Vec<String> {
        self.checked
            .document()
            .rules()
            .iter()
            .map(purrdf::shapes::srl::SrlRule::describe)
            .collect()
    }

    /// The number of data-block triples of the combined rule set.
    #[wasm_bindgen(getter = dataTriples)]
    #[must_use]
    pub fn data_triples(&self) -> usize {
        self.checked.document().data().len()
    }

    /// The IRIs of the imported rule sets, each once, in the order they were read.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn imported(&self) -> Vec<String> {
        self.checked.imported().to_vec()
    }

    /// The `VERSION` labels, in document order.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn versions(&self) -> Vec<String> {
        self.checked.document().versions().to_vec()
    }

    /// The number of stratification layers, or `undefined` below `"stratified"`, which
    /// does not stratify.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn strata(&self) -> Option<usize> {
        self.checked.strata().map(<[_]>::len)
    }

    /// The one-line summary every PurRDF host reports.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn summary(&self) -> String {
        self.checked.summary()
    }
}

/// Check a SPARQL 1.2 RL rule set. Native-testable core of [`shacl_check_rules`]; the
/// plain Rust [`ShapesError`] for the reason [`validate_to_sarif_impl`] gives.
pub(crate) fn check_rules_impl(
    srl: &str,
    srl_base: Option<&str>,
    import_iris: &[String],
    import_documents: &[String],
    level: Option<&str>,
) -> Result<purrdf_validate::CheckedRuleSet, ShapesError> {
    let imports = shapes_import_pairs(import_iris, import_documents)?;
    let level = purrdf_validate::parse_check_level(level)?;
    purrdf_validate::check_rules(srl, srl_base, &imports, level)
}

/// `shaclCheckRules(srl, srlBase?, importIris?, importDocuments?, level?)` → a
/// `ShaclRulesCheck`.
///
/// Checks the SPARQL 1.2 RL rule set `srl` WITHOUT evaluating it: the grammar, the
/// `IMPORTS` closure resolved from `importIris` / `importDocuments` (rule-set texts, as
/// `shaclApplyRules` takes them), well-formedness and stratification — every static check
/// `shaclApplyRules` applies before it runs — with no data graph read and no rule run.
/// `srlBase` is the rule set's base IRI.
///
/// `level` is how far the check goes, each level including the ones before it: `"syntax"`
/// (the grammar, for the rule set and every document its imports read), `"well-formed"`
/// (every rule, imported ones included, is well formed) or `"stratified"` (the combined
/// rule set can be stratified); omitted, `"stratified"`. Any other name throws.
///
/// Throws, naming the stage, for a rule set a check refuses: a syntax error, an import the
/// table does not supply or an entry its closure never names, an ill-formed rule, a rule
/// set that cannot be stratified. Call `.free()` on the result.
#[wasm_bindgen(js_name = shaclCheckRules)]
#[allow(clippy::needless_pass_by_value)] // binding ABI receives owned values
pub fn shacl_check_rules(
    srl: &str,
    srl_base: Option<String>,
    import_iris: Option<Vec<String>>,
    import_documents: Option<Vec<String>>,
    level: Option<String>,
) -> Result<ShaclRulesCheck, JsValue> {
    check_rules_impl(
        srl,
        srl_base.as_deref(),
        import_iris.as_deref().unwrap_or_default(),
        import_documents.as_deref().unwrap_or_default(),
        level.as_deref(),
    )
    .map(|checked| ShaclRulesCheck { checked })
    .map_err(shapes_rejection)
}

/// The expression selector's four optional inputs, as `shaclEvalNodeExpr` receives them:
/// `expr`, `exprAt`, `exprVia` and `exprTurtle`.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ExprInputs<'a> {
    pub(crate) expr: Option<&'a str>,
    pub(crate) at: Option<&'a str>,
    pub(crate) via: &'a [String],
    pub(crate) turtle: Option<&'a str>,
}

#[cfg(test)]
impl<'a> ExprInputs<'a> {
    /// `expr` alone — the node form.
    const fn node(expr: &'a str) -> Self {
        Self {
            expr: Some(expr),
            at: None,
            via: &[],
            turtle: None,
        }
    }
}

/// Evaluate one node expression. Native-testable core of [`shacl_eval_node_expr`]:
/// `scope` holds `NAME=TERM` bindings, and `expr` is mapped to the one selector it names
/// by [`purrdf_validate::ExprSelector::from_parts`].
///
/// `profile` is the dated XPath law the request selected, or `None` for the
/// compatibility regular expressions.
#[allow(
    clippy::too_many_arguments,
    reason = "each parameter is a distinct, independently-named input at the wasm boundary"
)]
pub(crate) fn eval_node_expr_impl(
    shapes_ttl: &str,
    shapes_base: Option<&str>,
    data_nt: &str,
    expr: ExprInputs<'_>,
    focus: &str,
    scope: &[String],
    import_iris: &[String],
    import_documents: &[String],
    profile: Option<Profile>,
) -> Result<purrdf_validate::NodeExprOutcome, XPathValidationError> {
    let via: Vec<&str> = expr.via.iter().map(String::as_str).collect();
    let expr = purrdf_validate::ExprSelector::from_parts(expr.expr, expr.at, &via, expr.turtle)
        .map_err(ShapesError::from)?;
    let imports = shapes_import_pairs(import_iris, import_documents)?;
    let bindings = scope
        .iter()
        .map(|binding| purrdf_validate::parse_scope_binding(binding))
        .collect::<Result<Vec<_>, _>>()
        .map_err(ShapesError::from)?;
    purrdf_validate::eval_node_expr_with_xpath_regex(
        &purrdf_validate::NodeExprRequest {
            shapes_ttl,
            shapes_base,
            data_nt,
            expr,
            focus,
            scope: &bindings,
            imports: &imports,
        },
        profile,
    )
}

/// One mandatory diagnostic of a shapes graph — a shape whose `sh:in` or `sh:xone` list is
/// empty — as the structured value every host carries: the rule, then the shape.
///
/// Like every other wasm-bindgen class in this package, this owns wasm memory and is
/// released with `.free()`.
#[wasm_bindgen]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShaclDiagnostic {
    /// The syntax rule's id.
    rule: String,
    /// The shape, as an N-Triples term.
    shape: String,
}

#[wasm_bindgen]
impl ShaclDiagnostic {
    /// The syntax rule's id: `in-minListLength` or `xone-minListLength` (SHACL 1.2 Core,
    /// Appendix A).
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn rule(&self) -> String {
        self.rule.clone()
    }

    /// The shape whose list is empty, as an N-Triples term (`<iri>` or `_:label`).
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn shape(&self) -> String {
        self.shape.clone()
    }
}

/// The shapes graph's mandatory diagnostics as this host's structured values.
fn diagnostic_values(diagnostics: &[purrdf_validate::MandatoryDiagnostic]) -> Vec<ShaclDiagnostic> {
    diagnostics
        .iter()
        .map(|diagnostic| ShaclDiagnostic {
            rule: diagnostic.rule.to_owned(),
            shape: diagnostic.shape.to_string(),
        })
        .collect()
}

/// The outcome of `shaclEvalNodeExpr`: the expression's output nodes and the shapes graph's
/// mandatory diagnostics.
///
/// Like every other wasm-bindgen class in this package, this owns wasm memory and is
/// released with `.free()`.
#[wasm_bindgen]
#[derive(Debug)]
pub struct ShaclNodeExprOutcome {
    /// The output nodes, as N-Triples 1.2 terms.
    outputs: Vec<String>,
    /// The mandatory diagnostics.
    diagnostics: Vec<ShaclDiagnostic>,
}

#[wasm_bindgen]
impl ShaclNodeExprOutcome {
    /// The output nodes, as N-Triples 1.2 terms in the order the expression's sequence
    /// semantics define.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn outputs(&self) -> Vec<String> {
        self.outputs.clone()
    }

    /// The shapes graph's mandatory diagnostics — one `{ rule, shape }` per shape of its
    /// `owl:imports` closure with an empty `sh:in` or `sh:xone` list — which every run
    /// reports. They change no output.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn diagnostics(&self) -> Vec<ShaclDiagnostic> {
        self.diagnostics.clone()
    }
}

/// The outcome of `shaclLintShapes`: the cold-certify report of a shapes graph.
///
/// Like every other wasm-bindgen class in this package, this owns wasm memory and is
/// released with `.free()`.
#[wasm_bindgen]
#[derive(Debug)]
pub struct ShaclLintReport {
    /// The engine's report.
    report: purrdf_validate::LintReport,
}

#[wasm_bindgen]
impl ShaclLintReport {
    /// Whether the report carries no finding: the loader accepted the graph, every
    /// `shacl-shacl.ttl` result is superseded (flagged there, well-formed SHACL 1.2 Core),
    /// no unexecuted query violates a pre-binding restriction and no mandatory diagnostic
    /// applies.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn clean(&self) -> bool {
        self.report.is_clean()
    }

    /// The finding count: one for a load refusal, plus every `shacl-shacl.ttl` result no
    /// supersession covers, plus every unexecuted query that violates a pre-binding
    /// restriction, plus every mandatory diagnostic (an empty `sh:in` or `sh:xone` list).
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn findings(&self) -> usize {
        self.report.findings()
    }

    /// The loader's refusal, or `undefined` when it accepted the graph.
    #[wasm_bindgen(getter = loadError)]
    #[must_use]
    pub fn load_error(&self) -> Option<String> {
        self.report.load_error().map(ToOwned::to_owned)
    }

    /// The whole report as the deterministic text every PurRDF host prints: the `load`,
    /// `shacl-shacl` (`result …` lines, `superseded NAME` where SHACL 1.2 Core makes the
    /// flagged graph well-formed), `functions` (`call BINDING <IRI> in OWNER`),
    /// `validators` (`alternative <COMPONENT> <ATTACHMENT> VALIDATOR LANGUAGE
    /// superseded-by-native`, one per validator declared for a built-in component) and
    /// `unexecuted` (`violation DECLARATION`, one per query that violates a pre-binding
    /// restriction and that nothing executes), `diagnostics` (`diagnostic RULE SHAPE`, one
    /// per shape whose `sh:in` or `sh:xone` list is empty, `RULE` being
    /// `in-minListLength` or `xone-minListLength`; each a finding, and the
    /// `shacl-shacl` warning on the same list is marked `diagnosed RULE` and not counted) and
    /// `unanchored-imports` (`unanchored
    /// SUBJECT OBJECT document -|<IRI>`, one per `owl:imports` triple of the closure whose
    /// subject is no anchor of its document, so it is data and imported nothing; never a
    /// finding) sections, then `findings N` and `clean true|false`.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn report(&self) -> String {
        self.report.render()
    }
}

/// Certify a shapes graph. Native-testable core of [`shacl_lint_shapes`].
pub(crate) fn lint_shapes_impl(
    shapes_ttl: &str,
    shapes_base: Option<&str>,
    import_iris: &[String],
    import_documents: &[String],
    shapes_graph: Option<&str>,
) -> Result<purrdf_validate::LintReport, ShapesError> {
    let imports = shapes_import_pairs(import_iris, import_documents)?;
    purrdf_validate::lint_shapes_ttl_with_shapes_graph(
        shapes_ttl,
        shapes_base,
        shapes_graph,
        &imports,
    )
}

/// `shaclLintShapes(shapesTtl, shapesBase?, importIris?, importDocuments?, shapesGraph?)`
/// → a `ShaclLintReport`.
///
/// Certifies a Turtle shapes graph COLD — its whole `owl:imports` closure, resolved
/// against `importIris` / `importDocuments` (see [`ShaclImportError`]): the loader's
/// verdict, every result of validating it against the W3C `shacl-shacl.ttl`, and which
/// implementation every node-expression function call binds to (`native`, `custom`,
/// `sparql-registered`, `host-extension`). Rejects with a [`ShaclImportError`] when the
/// closure is not in hand — never a report about the importing document alone. Otherwise
/// throws only when the document is not Turtle; a malformed shapes graph is a report with
/// findings, not an exception. `shapesGraph` configures the loader as `purrdf shapes lint
/// --shapes-graph` does (see [`shacl_validate_to_sarif`]). Call `.free()` on the result.
#[wasm_bindgen(js_name = shaclLintShapes)]
#[allow(clippy::needless_pass_by_value)] // binding ABI receives owned values
pub fn shacl_lint_shapes(
    shapes_ttl: &str,
    shapes_base: Option<String>,
    import_iris: Option<Vec<String>>,
    import_documents: Option<Vec<String>>,
    shapes_graph: Option<String>,
) -> Result<ShaclLintReport, JsValue> {
    lint_shapes_impl(
        shapes_ttl,
        shapes_base.as_deref(),
        import_iris.as_deref().unwrap_or_default(),
        import_documents.as_deref().unwrap_or_default(),
        shapes_graph.as_deref(),
    )
    .map(|report| ShaclLintReport { report })
    .map_err(shapes_rejection)
}

// ---------------------------------------------------------------------------
// Prepared shapes products
// ---------------------------------------------------------------------------

/// A refusal from the prepared-shapes-product admission boundary, thrown by the four
/// `shaclProduct*` functions.
///
/// `dimension` is the stable, matchable half: one of the codec's pinned kebab-case
/// labels (`magic`, `format-version`, `stage-id`, `profile`, `truncated`, `trailer`,
/// `section-digest`, `container-digest`, `dataset-identity`, `shapes-graph`,
/// `prefixes`, `base`, `vocabulary`, `function-registry`, `aggregate-registry`,
/// `property-function-registry`, `class-catalog`, `parse-configuration`,
/// `included-graphs`, `unsupported-capability`, `depth-limit`, `malformed`), or
/// `undefined` when the failure happened before any
/// product existed — a shapes or data DOCUMENT that did not parse was never admitted,
/// and naming a dimension for it would claim a product was inspected when none was.
///
/// `code` is the stable code of a refusal that is not about the product at all: a
/// native XPath resource refusal of the selected `xpathRegex` law carries its resource's
/// own code (`xpath-pattern-bytes`, `xpath-match-steps`, ...), exactly as a SPARQL
/// entry's `Error` does; every other refusal carries `undefined`.
///
/// `message` is prose for a human: it names the action that resolves the refusal,
/// not only the condition that caused it. Do not match on it.
#[wasm_bindgen]
#[derive(Debug, Clone)]
pub struct ShaclProductRefusal {
    /// The pinned kebab-case dimension label, absent for a pre-admission failure.
    dimension: Option<String>,
    /// A native XPath resource refusal's own code, absent for every other refusal.
    code: Option<String>,
    /// The prescriptive explanation, without the dimension label.
    message: String,
    /// The original native recursion or canonicalization refusal.
    native: Option<Box<JobError>>,
}

#[wasm_bindgen]
impl ShaclProductRefusal {
    /// The retained native cause, or `undefined`.
    #[wasm_bindgen(getter, js_name = nativeCause)]
    pub fn native_cause(&self) -> Result<Option<JsValue>, JsError> {
        self.native
            .as_deref()
            .map_or(Ok(None), JobError::native_cause)
    }

    /// Deterministic typed fields of the native refusal, or `undefined`.
    #[wasm_bindgen(getter, js_name = nativeCauseJson)]
    pub fn native_cause_json(&self) -> Result<Option<String>, JsError> {
        self.native
            .as_deref()
            .map_or(Ok(None), JobError::native_cause_json)
    }

    /// The admission dimension that refused, or `undefined`.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn dimension(&self) -> Option<String> {
        self.dimension.clone()
    }

    /// A native XPath resource refusal's own code (`xpath-pattern-bytes`, ...), or
    /// `undefined`.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn code(&self) -> Option<String> {
        self.code.clone()
    }

    /// The prescriptive explanation, without the dimension label.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn message(&self) -> String {
        self.message.clone()
    }

    /// `<dimension>: <message>`, or the message alone when there is no dimension —
    /// the codec's own rendering, so a host that only logs still sees the label.
    #[wasm_bindgen(js_name = toString)]
    #[must_use]
    pub fn to_js_string(&self) -> String {
        match &self.dimension {
            Some(dimension) => format!("{dimension}: {}", self.message),
            None => self.message.clone(),
        }
    }
}

impl From<ShapesProductRefusal> for ShaclProductRefusal {
    /// Carry the boundary's refusal across unchanged: the label where there is one,
    /// the prose either way. Nothing is re-worded and nothing is dropped.
    fn from(refusal: ShapesProductRefusal) -> Self {
        let dimension = refusal.dimension_label().map(ToOwned::to_owned);
        let message = refusal.message().into_owned();
        let canonical = purrdf_validate::canonical::native_canonical_cause(&refusal).cloned();
        let native = match refusal {
            ShapesProductRefusal::Shapes(error @ ShapesError::Recursion(_)) => {
                Some(Box::new(JobError::diagnostic_message(
                    purrdf_validate::native_error::diagnostic(SHACL_CODE, error, None),
                )))
            }
            // Carry the canonical cause before the wrapper attaches its receipts.
            // These properties are getter-only on this refusal class.
            other => Some(Box::new(if let Some(cause) = canonical {
                JobError::message(SHACL_CODE, message.clone())
                    .with_canonicalization("[]".to_owned(), Some(cause))
            } else {
                JobError::diagnostic_message(purrdf_validate::native_error::diagnostic(
                    SHACL_CODE, other, None,
                ))
            })),
        };
        Self {
            dimension,
            code: None,
            message,
            native,
        }
    }
}

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_name = Uint8Array)]
    type ProductBytes;
    #[wasm_bindgen(constructor, js_class = "Uint8Array")]
    fn product_bytes_value(bytes: &[u8]) -> ProductBytes;
}

/// Compile a Turtle shapes graph into a prepared product. Native-testable core.
///
/// Returns the plain Rust refusal so this is exercisable off wasm; the
/// `#[wasm_bindgen]` wrapper converts it to [`ShaclProductRefusal`].
#[cfg(test)]
pub(crate) fn pack_product_impl(
    shapes_ttl: &str,
    shapes_base: Option<&str>,
    import_iris: &[String],
    import_documents: &[String],
    shapes_graph: Option<&str>,
    control: &mut purrdf_core::CanonicalizationControl<'_>,
) -> Result<Vec<u8>, ShapesProductRefusal> {
    pack_product_request(
        shapes_ttl,
        shapes_base,
        import_iris,
        import_documents,
        shapes_graph,
        None,
        control,
    )
}

fn pack_product_request(
    shapes_ttl: &str,
    shapes_base: Option<&str>,
    import_iris: &[String],
    import_documents: &[String],
    shapes_graph: Option<&str>,
    recursion: Option<RecursionOptions>,
    control: &mut purrdf_core::CanonicalizationControl<'_>,
) -> Result<Vec<u8>, ShapesProductRefusal> {
    let imports =
        shapes_import_pairs(import_iris, import_documents).map_err(ShapesProductRefusal::Shapes)?;
    let mut options = purrdf_validate::ValidationOptions::default();
    if let Some(recursion) = recursion {
        options = options.with_recursion(recursion);
    }
    purrdf_validate::pack_shapes_product_with_options(
        shapes_ttl,
        shapes_base,
        shapes_graph,
        &imports,
        &options,
        control,
    )
}

/// `shaclPackProduct(shapesTtl, shapesBase?, importIris?, importDocuments?, shapesGraph?)`
/// → the prepared product as a `Uint8Array`.
///
/// Compile once, restore many times: the product carries the compiled SHACL model AND
/// the shapes dataset it came from, under a per-section SHA-256 and a whole-container
/// digest, plus the binding of every input it was compiled against.
///
/// Byte-deterministic — no clock, no randomness and no hash-iteration order reach the
/// writer — so two calls over the same shapes graph and base produce identical bytes
/// and a content-addressed cache key over them is stable.
///
/// `shapesBase` carries the same meaning it does on
/// [`shacl_validate_to_sarif`] — the shapes document's own base IRI, supplied by the
/// host because a wasm guest has no retrieval IRI to derive one from. It is RECORDED
/// in the product, so a restore resolves the same relative references without the
/// document.
///
/// `importIris` / `importDocuments` are the shapes graph's `owl:imports` table (see
/// [`ShaclImportError`]); the product carries the merged closure, so a restore needs no
/// documents. `shapesGraph` (see [`shacl_validate_to_sarif`]) is recorded in the product
/// and bound by its identity, as `purrdf shacl pack --shapes-graph` records it.
///
/// Rejects with a [`ShaclImportError`] — the same refusal `shaclValidateToSarif` raises —
/// when the shapes graph's `owl:imports` closure is not in hand, and with a
/// [`ShaclProductRefusal`] otherwise; call `.free()` on either when done.
#[wasm_bindgen(js_name = shaclPackProduct)]
#[allow(clippy::needless_pass_by_value)] // binding ABI receives owned values
pub fn shacl_pack_product(
    shapes_ttl: &str,
    shapes_base: Option<String>,
    import_iris: Option<Vec<String>>,
    import_documents: Option<Vec<String>>,
    shapes_graph: Option<String>,
    canonical_search: &str,
    cancel: Option<crate::query::CancellationToken>,
) -> Result<crate::canonical::CanonicalResult, JsValue> {
    pack_product_entry(
        shapes_ttl,
        shapes_base.as_deref(),
        import_iris.as_deref().unwrap_or_default(),
        import_documents.as_deref().unwrap_or_default(),
        shapes_graph.as_deref(),
        canonical_search,
        cancel.as_ref(),
        None,
    )
}

/// Pack a prepared product with an explicit SHACL fixed-point request.
#[wasm_bindgen(js_name = shaclPackProductWithRecursion)]
#[allow(clippy::needless_pass_by_value)] // binding ABI receives owned values
#[allow(clippy::too_many_arguments)] // one argument per request input
pub fn shacl_pack_product_with_recursion(
    shapes_ttl: &str,
    shapes_base: Option<String>,
    import_iris: Option<Vec<String>>,
    import_documents: Option<Vec<String>>,
    shapes_graph: Option<String>,
    canonical_search: &str,
    recursion: Option<JsValue>,
    recursion_max_pairs: Option<JsValue>,
    recursion_max_iterations: Option<JsValue>,
    cancel: Option<crate::query::CancellationToken>,
) -> Result<crate::canonical::CanonicalResult, JsValue> {
    let recursion = host_recursion(
        recursion.as_ref(),
        recursion_max_pairs.as_ref(),
        recursion_max_iterations.as_ref(),
    )
    .map_err(|error| crate::canonical::attach_evidence(error, "[]", None))?;
    pack_product_entry(
        shapes_ttl,
        shapes_base.as_deref(),
        import_iris.as_deref().unwrap_or_default(),
        import_documents.as_deref().unwrap_or_default(),
        shapes_graph.as_deref(),
        canonical_search,
        cancel.as_ref(),
        recursion,
    )
}

#[allow(clippy::too_many_arguments)] // shared boundary for both packing exports
fn pack_product_entry(
    shapes_ttl: &str,
    shapes_base: Option<&str>,
    import_iris: &[String],
    import_documents: &[String],
    shapes_graph: Option<&str>,
    canonical_search: &str,
    cancel: Option<&crate::query::CancellationToken>,
    recursion: Option<RecursionOptions>,
) -> Result<crate::canonical::CanonicalResult, JsValue> {
    let (value, receipts) = crate::canonical::run_with(
        canonical_search,
        cancel,
        |control| {
            pack_product_request(
                shapes_ttl,
                shapes_base,
                import_iris,
                import_documents,
                shapes_graph,
                recursion,
                control,
            )
        },
        |refusal| match refusal.import_error() {
            Some(error) => ShaclImportError::rejection(error),
            None => ShaclProductRefusal::from(refusal).into(),
        },
    )?;
    Ok(crate::canonical::CanonicalResult::new(
        ProductBytes::product_bytes_value(&value).into(),
        receipts,
    ))
}

/// Read a prepared product's self-description. Native-testable core.
pub(crate) fn product_explain_impl(product: &[u8]) -> Result<String, ShapesProductRefusal> {
    purrdf_validate::explain_shapes_product(product).map_err(ShapesProductRefusal::from)
}

/// `shaclProductExplain(product)` → what the product says it was compiled from, as
/// deterministic `key value` lines, WITHOUT admitting it.
///
/// The container format version, the preparation stage id and whether this build knows
/// it, the identity digest and every labelled identity component, then the recorded
/// parse inputs (base, `sh:shapesGraph` IRI, prefix map). This is what makes a named
/// refusal actionable: a restore rejected with `dimension === "prefixes"` is answered
/// by reading which prefix map the product actually carries, not by guessing.
///
/// Rejects with a [`ShaclProductRefusal`]; call `.free()` on it when done.
#[wasm_bindgen(js_name = shaclProductExplain)]
pub fn shacl_product_explain(product: &[u8]) -> Result<String, ShaclProductRefusal> {
    product_explain_impl(product).map_err(ShaclProductRefusal::from)
}

/// Corroborate a prepared product's carried dataset against its claimed identity.
/// Native-testable core.
pub(crate) fn product_certify_impl(
    product: &[u8],
    control: &mut purrdf_core::CanonicalizationControl<'_>,
) -> Result<(), ShapesProductRefusal> {
    purrdf_validate::certify_shapes_product(product, control).map_err(ShapesProductRefusal::from)
}

/// `shaclProductCertify(product)` → resolves when the product's shapes dataset
/// canonicalizes to the digest its own identity binding claims.
///
/// The codec's COLD path, and deliberately unreachable from a restore:
/// canonicalization is a graph-isomorphism computation over the shapes graph's blank
/// nodes and can cost more than the shapes parse a product exists to eliminate. Call
/// it from a build step or a test, not before every validation —
/// `shaclProductValidateToSarif` already verifies every section digest and the whole
/// container.
///
/// Rejects with a [`ShaclProductRefusal`]; call `.free()` on it when done.
#[wasm_bindgen(js_name = shaclProductCertify)]
#[expect(
    clippy::needless_pass_by_value,
    reason = "wasm-bindgen requires owned optional exported-class handles; optional references have no ABI conversion"
)]
pub fn shacl_product_certify(
    product: &[u8],
    canonical_search: &str,
    cancel: Option<crate::query::CancellationToken>,
) -> Result<crate::canonical::CanonicalResult, JsValue> {
    let ((), receipts) = crate::canonical::run_with(
        canonical_search,
        cancel.as_ref(),
        |control| product_certify_impl(product, control),
        |refusal| ShaclProductRefusal::from(refusal).into(),
    )?;
    Ok(crate::canonical::CanonicalResult::new(
        JsValue::UNDEFINED,
        receipts,
    ))
}

/// Admit a prepared product and validate a data graph with it. Native-testable core.
pub(crate) fn product_validate_impl(
    product: &[u8],
    data_nt: &str,
) -> Result<String, ShapesProductRefusal> {
    purrdf_validate::validate_with_shapes_product(
        product,
        data_nt,
        &purrdf_validate::SarifOptions::default(),
    )
}

/// Rebuild a prepared product and validate a data graph with it. Native-testable
/// core.
pub(crate) fn product_validate_rebuild_impl(
    product: &[u8],
    data_nt: &str,
) -> Result<String, ShapesProductRefusal> {
    purrdf_validate::validate_with_rebuilt_shapes_product(
        product,
        data_nt,
        &purrdf_validate::SarifOptions::default(),
    )
}

/// Rebuild a prepared product bound to an expected identity and validate a data
/// graph with it. Native-testable core.
///
/// The selector arrives as TEXT for the same reason it does on
/// [`product_validate_expecting_impl`]: it is the only shape a JavaScript host
/// can hold it in, and decoding it here rather than at the boundary keeps this
/// exercisable off wasm exactly as its siblings are.
pub(crate) fn product_validate_rebuild_expecting_impl(
    product: &[u8],
    data_nt: &str,
    expect_identity: &str,
) -> Result<String, ShaclProductRefusal> {
    // A selector that is not 64 hexadecimal digits refused BEFORE the product is
    // opened, so the refusal carries no dimension: nothing was inspected, and
    // naming a dimension would claim the product was at fault for the caller's
    // argument.
    let expected = expected_identity(expect_identity)?;
    purrdf_validate::validate_with_rebuilt_shapes_product_expecting(
        product,
        data_nt,
        &expected,
        &purrdf_validate::SarifOptions::default(),
    )
    .map_err(ShaclProductRefusal::from)
}

/// Admit a prepared product bound to an expected identity and validate a data graph
/// with it. Native-testable core.
///
/// The selector arrives as TEXT because that is the only shape a JavaScript host can
/// hold it in, and it is decoded here rather than at the boundary so this is
/// exercisable off wasm exactly as its siblings are.
///
/// This core returns the GUEST-facing refusal where its siblings return the plain Rust
/// one, because it is the only product entry point with a failure the Rust type cannot
/// spell honestly: a selector that is not a digest is neither an admission refusal nor
/// a shapes document that did not parse. Converting at the wasm wrapper would mean
/// inventing one of those two claims here and unpicking it there.
pub(crate) fn product_validate_expecting_impl(
    product: &[u8],
    data_nt: &str,
    expect_identity: &str,
) -> Result<String, ShaclProductRefusal> {
    // A selector that is not 64 hexadecimal digits refused BEFORE the product is
    // opened, so the refusal carries no dimension: nothing was inspected, and naming
    // a dimension would claim the product was at fault for the caller's argument.
    let expected = expected_identity(expect_identity)?;
    purrdf_validate::validate_with_shapes_product_expecting(
        product,
        data_nt,
        &expected,
        &purrdf_validate::SarifOptions::default(),
    )
    .map_err(ShaclProductRefusal::from)
}

// ---------------------------------------------------------------------------
// Validation under a dated native XPath regex law
// ---------------------------------------------------------------------------

/// The dated law a validating entry's `xpathRegex` selects, refused in the words every
/// surface uses (see [`crate::xpath_regex`]) as the shapes-graph entries' own error.
fn shapes_profile(name: Option<&str>) -> Result<Option<Profile>, ShapesError> {
    crate::xpath_regex::parse(name).map_err(ShapesError::Invalid)
}

/// The SHACL law a validating entry's `shaclProfile` selects, beside the `xpathRegex` it
/// was called with: the one reading every host shares
/// ([`purrdf_validate::requested_shacl_profile`]), refused as the shapes-graph entries' own
/// error. `None` is the compatibility law.
fn requested_law(
    name: Option<&str>,
    xpath_regex: Option<Profile>,
) -> Result<Option<ShaclProfile>, ShapesError> {
    purrdf_validate::requested_shacl_profile(name, xpath_regex).map_err(ShapesError::ProfileRequest)
}

/// [`shapes_profile`] for a product entry: refused before the product is opened, so
/// the refusal names no admission dimension.
fn product_profile(name: Option<&str>) -> Result<Option<Profile>, ShaclProductRefusal> {
    crate::xpath_regex::parse(name).map_err(|message| ShaclProductRefusal {
        dimension: None,
        code: None,
        message,
        native: None,
    })
}

/// The words a selected validation's failure rejects with, on the synchronous and the
/// asynchronous lane alike: a shapes error's own ([`shapes_error_message`]), and a native
/// pattern refusal's, a SHACL-driven query's diagnostic's or another execution failure's
/// as it renders itself — a resource refusal's starting with its own code. There is no
/// partial report.
#[cfg(test)]
pub(crate) fn selected_error_message(error: &XPathValidationError) -> String {
    match error {
        XPathValidationError::Shapes(error) => shapes_error_message(error),
        other => other.to_string(),
    }
}

/// The stable code a selected validation's failure is reported under: a native XPath
/// resource refusal's own [`Resource::code`](purrdf_core::xsd_regex::xpath::Resource::code)
/// (`xpath-pattern-bytes`, `xpath-match-steps`, ...), whether the pattern matcher or a
/// SHACL-driven query refused, exactly as a SPARQL entry's refusal is; `None` for any
/// other failure, which keeps its lane's existing classification.
pub(crate) fn selected_refusal_code(error: &XPathValidationError) -> Option<&'static str> {
    purrdf_validate::xpath_regex::validation_refusal_code(error)
}

/// Validate `data_nt` with `product`, admitted or (`rebuild`) rebuilt, only from the
/// product `expected` names when it names one, under the dated law `profile`
/// ([`purrdf_validate::validate_with_shapes_product_with_xpath_regex`] and its rebuild
/// twin). A law's refusal names no admission dimension.
fn product_selected_impl(
    product: &[u8],
    data_nt: &str,
    expected: Option<&[u8; 32]>,
    rebuild: bool,
    profile: Option<Profile>,
    recursion: Option<RecursionOptions>,
) -> Result<String, ShaclProductRefusal> {
    let mut options = purrdf_validate::SarifOptions::default();
    if let Some(recursion) = recursion {
        options.validation = options.validation.with_recursion(recursion);
    }
    let validated = if rebuild {
        purrdf_validate::validate_with_rebuilt_shapes_product_with_xpath_regex(
            product, data_nt, expected, &options, profile,
        )
    } else {
        purrdf_validate::validate_with_shapes_product_with_xpath_regex(
            product, data_nt, expected, &options, profile,
        )
    };
    validated.map_err(|error| match error {
        SelectedProductError::Product(refusal) => ShaclProductRefusal::from(refusal),
        SelectedProductError::Law(XPathValidationError::Shapes(error)) => {
            ShaclProductRefusal::from(ShapesProductRefusal::Shapes(error))
        }
        SelectedProductError::Law(error) => ShaclProductRefusal {
            dimension: None,
            code: selected_refusal_code(&error).map(ToOwned::to_owned),
            message: error.to_string(),
            native: None,
        },
    })
}

/// The selector `expect_identity` names, refused before the product is opened.
fn expected_identity(expect_identity: &str) -> Result<[u8; 32], ShaclProductRefusal> {
    purrdf_validate::parse_identity_digest(expect_identity).map_err(|message| ShaclProductRefusal {
        dimension: None,
        code: None,
        message,
        native: None,
    })
}

/// Resolve the host selectors before either admitting or rebuilding the product.
fn product_validation_request(
    product: &[u8],
    data_nt: &str,
    identity: Option<&str>,
    rebuild: bool,
    xpath_regex: Option<&str>,
    recursion: Option<RecursionOptions>,
) -> Result<String, ShaclProductRefusal> {
    let profile = product_profile(xpath_regex)?;
    if profile.is_none() && recursion.is_none() {
        return match (rebuild, identity) {
            (false, None) => product_validate_impl(product, data_nt).map_err(Into::into),
            (true, None) => product_validate_rebuild_impl(product, data_nt).map_err(Into::into),
            (false, Some(digest)) => product_validate_expecting_impl(product, data_nt, digest),
            (true, Some(digest)) => {
                product_validate_rebuild_expecting_impl(product, data_nt, digest)
            }
        };
    }
    let expected = identity.map(expected_identity).transpose()?;
    product_selected_impl(
        product,
        data_nt,
        expected.as_ref(),
        rebuild,
        profile,
        recursion,
    )
}

// ---------------------------------------------------------------------------
// The entries that can evaluate SPARQL, and the requests both lanes run
// ---------------------------------------------------------------------------

/// Declare every SHACL entry point that can evaluate SPARQL once, from one argument
/// list and one body: the body as a function of the arguments (in `requests`, the one
/// body both lanes execute), the synchronous `#[wasm_bindgen]` entry that calls it, the
/// [`ShaclRequest`] variant that carries the arguments as one value, and the
/// [`ShaclJobRequest`] constructor the asynchronous twin builds that value with. Adding
/// or reordering an argument is one edit here.
///
/// Every entry evaluates patterns, so each is declared `selecting xpath_regex`: it also
/// takes the dated XPath law (`xpathRegex`) after its synchronous document and limit arguments
/// (`None` keeping the compatibility law). Its asynchronous twin
/// takes the law in its options object instead, so the host options keep following the
/// positional arguments where they always have: the constructor leaves it unset and the
/// job installs it from its options ([`ShaclRequest::select_xpath_regex`]).
/// Rule entries append raw coordinate arguments only on the synchronous export; their
/// constructors retain their arity and the job installs owned inputs from its options.
macro_rules! shacl_sync_entry {
    ($operation:expr) => {
        $operation.map_err(ShaclFailure::into_rejection)
    };
    ($operation:expr, canonical($policy:ident, $cancel:ident, $control:ident)) => {{
        let (mut value, receipts) = crate::canonical::run_with(
            &$policy,
            $cancel.as_ref(),
            |$control| $operation,
            ShaclFailure::into_rejection,
        )?;
        value.canonicalization_json = receipts;
        Ok(value)
    }};
}

macro_rules! shacl_job_entry {
    ($stop:expr, $operation:expr) => {
        $operation.map_or_else(ShaclFailure::into_outcome, ShaclAnswer::into_outcome)
    };
    ($stop:expr, $operation:expr, canonical($policy:ident, $control:ident)) => {{
        let policy = match purrdf_validate::canonical::parse_policy(&$policy) {
            Ok(policy) => policy,
            Err(error) => {
                return JobOutcome::Failed(
                    JobError::diagnostic_message(purrdf_validate::native_error::diagnostic(
                        SHACL_CODE, error, None,
                    ))
                    .with_canonicalization("[]".to_owned(), None),
                );
            }
        };
        let executed = purrdf_validate::canonical::execute(policy, $stop, |$control| $operation);
        let receipts = purrdf_validate::canonical::receipts_json(&executed.receipts).to_string();
        match executed.result {
            Ok(mut value) => {
                value.canonicalization_json = receipts;
                value.into_outcome()
            }
            Err(error) => {
                let cause = purrdf_validate::canonical::native_canonical_cause(&error).cloned();
                if cause.is_some() {
                    JobOutcome::Failed(
                        JobError::message(SHACL_CODE, error.to_string())
                            .with_canonicalization(receipts, cause),
                    )
                } else {
                    match error.into_outcome() {
                        JobOutcome::Failed(error) => {
                            JobOutcome::Failed(error.with_canonicalization(receipts, None))
                        }
                        JobOutcome::Refused(refusal) => JobOutcome::Refused(
                            ShaclRefusal::Canonical(Box::new(refusal), receipts),
                        ),
                        _ => unreachable!("a failed SHACL request must produce a refusal"),
                    }
                }
            }
        }
    }};
}

macro_rules! shacl_decode_coordinates {
    ((), ()) => {};
    (($coordinates:ident, $now:ident, $seed:ident), ()) => {
        let $coordinates =
            crate::query::QueryEngine::coordinate_inputs($now.as_ref(), $seed.as_ref())?;
    };
    (($coordinates:ident, $now:ident, $seed:ident), ($policy:ident)) => {
        let $coordinates =
            crate::query::QueryEngine::coordinate_inputs($now.as_ref(), $seed.as_ref())
                .map_err(|error| crate::canonical::attach_evidence(error, "[]", None))?;
    };
}

/// Decode a SHACL recursion request and keep the native refusal.
pub(crate) fn decode_recursion(
    mode: Option<&str>,
    max_pairs: Option<u64>,
    max_iterations: Option<u64>,
) -> Result<Option<RecursionOptions>, JobError> {
    purrdf_validate::requested_shacl_recursion(mode, max_pairs, max_iterations).map_err(|cause| {
        JobError::diagnostic_message(purrdf_validate::native_error::diagnostic(
            "shacl-recursion-request",
            cause,
            None,
        ))
    })
}

fn host_recursion(
    mode: Option<&JsValue>,
    max_pairs: Option<&JsValue>,
    max_iterations: Option<&JsValue>,
) -> Result<Option<RecursionOptions>, JsValue> {
    use crate::async_query::{read_limit, read_text};

    let mode = mode
        .filter(|value| !value.is_null())
        .map(|value| read_text("recursion", value).map_err(|error| error.to_js()))
        .transpose()?;
    let limit = |key, value: Option<&JsValue>| {
        value
            .filter(|value| !value.is_null())
            .map(|value| read_limit(key, value).map_err(|error| error.to_js()))
            .transpose()
    };
    decode_recursion(
        mode.as_deref(),
        limit("recursionMaxPairs", max_pairs)?,
        limit("recursionMaxIterations", max_iterations)?,
    )
    .map_err(|error| error.to_js())
}

macro_rules! shacl_default_recursion {
    ($recursion:ident) => {
        None
    };
}

/// Validate the whole graph with an explicit SHACL fixed-point request.
#[wasm_bindgen(js_name = shaclValidateToSarifWithRecursion)]
#[allow(clippy::needless_pass_by_value)] // binding ABI receives owned values
#[allow(clippy::too_many_arguments)] // one argument per request input
pub fn shacl_validate_to_sarif_with_recursion(
    shapes_ttl: String,
    data_nt: String,
    shapes_base: Option<String>,
    conformance_disallows: Option<Vec<String>>,
    import_iris: Option<Vec<String>>,
    import_documents: Option<Vec<String>>,
    shapes_graph: Option<String>,
    subclass_of_in_shapes_graph: Option<bool>,
    xpath_regex: Option<String>,
    shacl_profile: Option<String>,
    recursion: Option<JsValue>,
    recursion_max_pairs: Option<JsValue>,
    recursion_max_iterations: Option<JsValue>,
) -> Result<String, JsValue> {
    let recursion = host_recursion(
        recursion.as_ref(),
        recursion_max_pairs.as_ref(),
        recursion_max_iterations.as_ref(),
    )?;
    shacl_sync_entry!(requests::validate_to_sarif(
        shapes_ttl,
        data_nt,
        shapes_base,
        conformance_disallows,
        import_iris,
        import_documents,
        shapes_graph,
        subclass_of_in_shapes_graph,
        xpath_regex,
        shacl_profile,
        recursion,
    ))
}

/// Validate a graph change with an explicit SHACL fixed-point request.
#[wasm_bindgen(js_name = shaclValidateChangesToSarifWithRecursion)]
#[allow(clippy::needless_pass_by_value)] // binding ABI receives owned values
#[allow(clippy::too_many_arguments)] // one argument per request input
pub fn shacl_validate_changes_to_sarif_with_recursion(
    shapes_ttl: String,
    data_nt: String,
    added_nt: Option<String>,
    removed_nt: Option<String>,
    shapes_base: Option<String>,
    import_iris: Option<Vec<String>>,
    import_documents: Option<Vec<String>>,
    shapes_graph: Option<String>,
    xpath_regex: Option<String>,
    recursion: Option<JsValue>,
    recursion_max_pairs: Option<JsValue>,
    recursion_max_iterations: Option<JsValue>,
) -> Result<ShaclChangeValidation, JsValue> {
    let recursion = host_recursion(
        recursion.as_ref(),
        recursion_max_pairs.as_ref(),
        recursion_max_iterations.as_ref(),
    )?;
    shacl_sync_entry!(requests::validate_changes_to_sarif(
        shapes_ttl,
        data_nt,
        added_nt,
        removed_nt,
        shapes_base,
        import_iris,
        import_documents,
        shapes_graph,
        xpath_regex,
        recursion,
    ))
}

/// Validate with an admitted or rebuilt prepared product and a fixed-point request.
#[wasm_bindgen(js_name = shaclProductValidateToSarifWithRecursion)]
#[allow(clippy::needless_pass_by_value)] // binding ABI receives owned values
#[allow(clippy::too_many_arguments)] // one argument per request input
pub fn shacl_product_validate_to_sarif_with_recursion(
    product: &[u8],
    data_nt: &str,
    rebuild: bool,
    expect_identity: Option<String>,
    xpath_regex: Option<String>,
    recursion: Option<JsValue>,
    recursion_max_pairs: Option<JsValue>,
    recursion_max_iterations: Option<JsValue>,
) -> Result<String, JsValue> {
    let recursion = host_recursion(
        recursion.as_ref(),
        recursion_max_pairs.as_ref(),
        recursion_max_iterations.as_ref(),
    )?;
    shacl_sync_entry!(product_validation_request(
        product,
        data_nt,
        expect_identity.as_deref(),
        rebuild,
        xpath_regex.as_deref(),
        recursion,
    ))
}

macro_rules! shacl_entries {
    ($(
        $(#[$meta:meta])*
        $js:ident: fn $sync:ident($($param:ident: $ty:ty),* $(,)?)
            selecting $selection:ident $(law $law:ident)?
            $(coordinates($now:ident, $seed:ident) as $coordinates:ident)?
            $(canonical($policy:ident, $control:ident, $cancel:ident))?
            $(recursion($recursion:ident))?
            -> Result<$out:ty, $err:ty>
            => $variant:ident, $ctor_js:ident / $ctor:ident
            $body:block
    )*) => {
        /// Each request's body: the one function its synchronous entry and its
        /// asynchronous job both run, named for the request's [`ShaclJobRequest`]
        /// constructor.
        pub(crate) mod requests {
            #[allow(clippy::wildcard_imports)] // a body names what its entry names
            use super::*;

            $(
                #[doc = concat!("`", stringify!($js), "`'s body.")]
                #[allow(clippy::too_many_arguments)] // one argument per request input
                #[allow(clippy::needless_pass_by_value)] // the request owns its arguments
                pub(crate) fn $ctor(
                    $($param: $ty,)* $selection: Option<String> $(, $law: Option<String>)?
                    $(, $coordinates: purrdf_validate::query::CoordinateInputs)?
                    $(, $control: &mut purrdf_core::CanonicalizationControl<'_>)?
                    $(, $recursion: Option<RecursionOptions>)?
                ) -> Result<$out, $err> $body
            )*
        }

        /// The arguments of one SHACL entry point that can evaluate SPARQL, as one value:
        /// what its synchronous entry runs, and what an asynchronous job carries.
        #[derive(Debug)]
        pub(crate) enum ShaclRequest {
            $(
                #[doc = concat!("`", stringify!($js), "`'s arguments.")]
                $variant { $($param: $ty,)* $selection: Option<String>, $($law: Option<String>,)?
                    $($coordinates: purrdf_validate::query::CoordinateInputs,)? $($policy: String,)?
                    $($recursion: Option<RecursionOptions>,)? },
            )*
        }

        impl ShaclRequest {
            /// Run the request as a job: its entry's own body, the answer or refusal
            /// carried as the value its synchronous entry returns or throws.
            pub(crate) fn run_job(self, stop: Option<&dyn purrdf_core::StopSignal>) -> JobOutcome {
                match self {
                    $(Self::$variant { $($param,)* $selection, $($law,)? $($coordinates,)? $($policy,)? $($recursion,)? } => {
                        shacl_job_entry!(stop, requests::$ctor($($param,)* $selection $(, $law)? $(, $coordinates)? $(, $control)? $(, $recursion)?)
                            $(, canonical($policy, $control))?)
                    })*
                }
            }

            /// Install the dated XPath law the job's options name, by its stable name.
            pub(crate) fn select_xpath_regex(&mut self, name: Option<String>) {
                match self {
                    $(Self::$variant { $selection, .. } => *$selection = name,)*
                }
            }

            /// Admit explicit recursion settings for text and prepared-product validation.
            pub(crate) fn select_recursion(
                &mut self,
                options: Option<RecursionOptions>,
            ) -> Result<(), &'static str> {
                match self {
                    $($(Self::$variant { $recursion, .. } => {
                        *$recursion = options;
                        Ok(())
                    },)?)*
                    _ => options.map_or(Ok(()), |_| {
                        Err("recursion options apply only to SHACL text and prepared-product validation")
                    }),
                }
            }

            /// Admit owned execution controls only for actual rule requests.
            pub(crate) fn select_coordinates(
                &mut self,
                inputs: purrdf_validate::query::CoordinateInputs,
            ) -> Result<(), String> {
                match self {
                    $($(Self::$variant { $coordinates, .. } => {
                        *$coordinates = inputs;
                        Ok(())
                    },)?)*
                    _ => {
                        let (now, seed) = inputs.into_parts();
                        if now.is_some() || seed.is_some() {
                            Err("now and entropySeed apply only to entailment and rule execution".to_owned())
                        } else {
                            Ok(())
                        }
                    }
                }
            }

            /// Install the exact dated SHACL law the job's options name, by its stable id.
            ///
            /// # Errors
            /// A request whose synchronous entry takes no SHACL law: the option would be
            /// read and ignored, so it is refused by name.
            pub(crate) fn select_shacl_profile(
                &mut self,
                name: Option<String>,
            ) -> Result<(), String> {
                match self {
                    $($(Self::$variant { $law, .. } => {
                        *$law = name;
                        Ok(())
                    })?)*
                    _ => name.map_or(Ok(()), |_| {
                        Err("shaclProfile applies only to a validation twin".to_owned())
                    }),
                }
            }
        }

        $(
            $(#[$meta])*
            #[wasm_bindgen(js_name = $js)]
            #[allow(clippy::needless_pass_by_value)] // binding ABI receives owned values
            #[allow(clippy::too_many_arguments)] // one argument per request input
            pub fn $sync(
                $($param: $ty,)* $selection: Option<String> $(, $law: Option<String>)?
                $(, $now: Option<JsValue>, $seed: Option<JsValue>)?
                $(, $policy: String, $cancel: Option<crate::query::CancellationToken>)?
            ) -> Result<$out, JsValue> {
                shacl_decode_coordinates!(($($coordinates, $now, $seed)?), ($($policy)?));
                shacl_sync_entry!(requests::$ctor($($param,)* $selection $(, $law)? $(, $coordinates)? $(, $control)? $(, shacl_default_recursion!($recursion))?)
                    $(, canonical($policy, $cancel, $control))?)
            }

        )*

        /// A SHACL request an asynchronous twin hands `AsyncJob.beginShacl`: built by the
        /// constructor named for its synchronous entry, over exactly that entry's
        /// positional arguments, and consumed by the job that runs it.
        #[wasm_bindgen]
        #[derive(Debug)]
        pub struct ShaclJobRequest {
            request: ShaclRequest,
        }

        impl ShaclJobRequest {
            /// The request, for the job that runs it.
            pub(crate) fn into_request(self) -> ShaclRequest {
                self.request
            }
        }

        #[wasm_bindgen]
        impl ShaclJobRequest {
            $(
                #[doc = concat!(
                    "The request `", stringify!($js), "` runs, over exactly its positional \
                     arguments."
                )]
                #[wasm_bindgen(js_name = $ctor_js)]
                #[allow(clippy::too_many_arguments)] // one argument per request input
                #[must_use]
                pub fn $ctor($($param: $ty,)* $($policy: String)?) -> Self {
                    Self {
                        request: ShaclRequest::$variant {
                            $($param,)* $selection: None, $($law: None,)?
                            $($coordinates: purrdf_validate::query::CoordinateInputs::default(),)?
                            $($policy,)?
                            $($recursion: None,)?
                        },
                    }
                }
            )*
        }
    };
}

shacl_entries! {
    /// `shaclValidateToSarif(shapesTtl, dataNt, shapesBase?, conformanceDisallows?,
    /// importIris?, importDocuments?, shapesGraph?, subClassOfInShapesGraph?, xpathRegex?)`
    /// → a SARIF 2.1.0 JSON string.
    ///
    /// `shapesTtl` is a Turtle shapes graph; `dataNt` is an N-Triples data graph.
    /// Throws (rejects) if either graph fails to parse.
    ///
    /// `conformanceDisallows` is the conformance-disallow set: severity IRIs whose results make
    /// the data non-conforming. Omitted, it is SHACL's default set (`sh:Violation`,
    /// `sh:Warning`, `sh:Info`); an empty array or a non-IRI throws. The log's run carries
    /// `properties.shaclConforms` and `properties.shaclConformanceDisallows` (the set the
    /// report was judged against), because the results alone cannot say whether the data
    /// conforms: an `sh:Debug` / `sh:Trace` result — SARIF `kind` `informational`, `level`
    /// `none` — appears in the log of a conforming report.
    ///
    /// `shapesBase` is the base IRI the SHAPES document's relative IRI references resolve
    /// against. A browser or Node host has no retrieval IRI of its own — it was handed a
    /// string — so PurRDF will not invent one; omit it and a relative reference is a hard
    /// `iri-relative-no-base` naming the remedy. Passing the document's own URL is what makes
    /// `<PersonShape>` in a fetched shapes graph mean what its author wrote. `dataNt` needs
    /// no such parameter: N-Triples admits no relative IRI by grammar.
    ///
    /// `importIris` / `importDocuments` are the shapes graph's `owl:imports` table (see
    /// [`ShaclImportError`]); an incomplete closure rejects with that class.
    ///
    /// `shapesGraph` is the IRI SHACL-SPARQL sees the shapes graph under, as `purrdf validate
    /// --shapes-graph` names it: `$shapesGraph` is pre-bound to it and `GRAPH $shapesGraph {
    /// … }` reads the shapes graph — SHACL 1.0's pre-binding, which SHACL 1.2 removed.
    /// Omitted, no graph is named and `$shapesGraph` is an ordinary variable. A relative IRI
    /// resolves against `shapesBase`; one with no base throws (`iri-relative-no-base`).
    ///
    /// `subClassOfInShapesGraph` is SHACL 1.2 Core §6.3's parameter of that name: `true`
    /// reads the shapes graph's `rdfs:subClassOf` triples, in addition to the data graph's,
    /// wherever SHACL type decides class membership (`sh:targetClass`, implicit class targets,
    /// `sh:class`, `sh:rootClass`, `shnex:instancesOf`). Omitted or `false`, the
    /// specification's default: the data graph alone.
    ///
    /// `xpathRegex` is the stable name of the dated native XPath law `sh:pattern`, and the
    /// `REGEX`/`REPLACE` of SPARQL-based targets, constraints and SHACL-AF functions,
    /// evaluate under: `"xpath-2.0-2010-12-14"` or `"xpath-3.1-2017-03-21"`, matched
    /// exactly. Omitted, the compatibility pattern behaviour is unchanged. A name that
    /// selects no law throws, listing the accepted names. A pattern the law's grammar
    /// refuses stays an ordinary validation result; a native resource refusal throws with
    /// its resource code and no report.
    ///
    /// `shaclProfile` is the stable id of the exact dated SHACL law the validation runs
    /// under: `"shacl-rec-2017-07-20"`, `"shacl-wd-2026-09-18"` or `"shacl-ed-2026-10-16"`,
    /// decoded once, exactly, by `purrdf_validate::complete_profile`. Omitted, the
    /// compatibility law runs, unchanged. An id that names no law throws with the
    /// `unsupported-profile` status, a shapes graph the law's text refuses throws at load,
    /// and an `xpathRegex` naming a law other than the one the dated law requires throws.
    shaclValidateToSarif: fn shacl_validate_to_sarif(
        shapes_ttl: String,
        data_nt: String,
        shapes_base: Option<String>,
        conformance_disallows: Option<Vec<String>>,
        import_iris: Option<Vec<String>>,
        import_documents: Option<Vec<String>>,
        shapes_graph: Option<String>,
        subclass_of_in_shapes_graph: Option<bool>,
    ) selecting xpath_regex law shacl_profile
      recursion(recursion)
      -> Result<String, XPathValidationError> => ValidateToSarif, validateToSarif / validate_to_sarif
    {
        let xpath_profile = shapes_profile(xpath_regex.as_deref())?;
        validate_to_sarif_with_options_impl(
            &shapes_ttl,
            shapes_base.as_deref(),
            &data_nt,
            conformance_disallows.as_deref(),
            import_iris.as_deref().unwrap_or_default(),
            import_documents.as_deref().unwrap_or_default(),
            shapes_graph.as_deref(),
            subclass_of_in_shapes_graph.unwrap_or(false),
            xpath_profile,
            requested_law(shacl_profile.as_deref(), xpath_profile)?,
            recursion,
        )
    }

    /// `shaclValidateChangesToSarif(shapesTtl, dataNt, addedNt?, removedNt?, shapesBase?,
    /// importIris?, importDocuments?, shapesGraph?, xpathRegex?)` → a
    /// `ShaclChangeValidation` carrying a SARIF 2.1.0 JSON string and its scope.
    ///
    /// The incremental twin of [`shacl_validate_to_sarif`]: instead of re-validating
    /// the whole graph after an edit, hand it both halves of the delta and the engine
    /// expands the change into the focus nodes it can move and re-validates exactly
    /// those. A host that edits a graph and asks *what did my last change break?* pays
    /// for the change rather than for the graph.
    ///
    /// `addedNt` is the rows joining `dataNt` and `removedNt` the rows leaving it,
    /// each an N-Triples string or omitted. Both halves, because a verdict moves when
    /// a row leaves the graph as readily as when one joins, and one parameter would be
    /// half a delta. Additions apply before removals, so a change naming the same row
    /// on both halves settles on *removed*; a removal naming a row `dataNt` does not
    /// carry retracts nothing rather than throwing, because a change set describes
    /// what moved and does not assert what the base contained.
    ///
    /// `shapesBase` carries the same meaning it does on [`shacl_validate_to_sarif`] —
    /// the shapes document's own base IRI, supplied by the host because a wasm guest
    /// has no retrieval IRI to derive one from.
    ///
    /// **Read `bounded` before the log.** It decides what the log MEANS; see
    /// [`ShaclChangeValidation`]. The unbounded fallback is not optional — a short
    /// expansion and a clean bill of health are indistinguishable in a report.
    ///
    /// `importIris` / `importDocuments` are the shapes graph's `owl:imports` table (see
    /// [`ShaclImportError`]), and `shapesGraph` the IRI SHACL-SPARQL sees the shapes graph
    /// under, exactly as [`shacl_validate_to_sarif`] takes them; so is `xpathRegex`, the
    /// dated pattern law both the expansion and the re-validation run under.
    ///
    /// Throws (rejects) if the shapes graph or any of the three N-Triples documents
    /// fails to parse, and with a [`ShaclImportError`] when the shapes graph's
    /// `owl:imports` closure is not in hand. Call `.free()` on the returned object when
    /// done.
    shaclValidateChangesToSarif: fn shacl_validate_changes_to_sarif(
        shapes_ttl: String,
        data_nt: String,
        added_nt: Option<String>,
        removed_nt: Option<String>,
        shapes_base: Option<String>,
        import_iris: Option<Vec<String>>,
        import_documents: Option<Vec<String>>,
        shapes_graph: Option<String>,
    ) selecting xpath_regex
      recursion(recursion)
      -> Result<ShaclChangeValidation, XPathValidationError> => ValidateChangesToSarif, validateChangesToSarif / validate_changes_to_sarif
    {
        let (sarif, scope) = validate_changes_to_sarif_impl(
            &shapes_ttl,
            shapes_base.as_deref(),
            &data_nt,
            added_nt.as_deref(),
            removed_nt.as_deref(),
            import_iris.as_deref().unwrap_or_default(),
            import_documents.as_deref().unwrap_or_default(),
            shapes_graph.as_deref(),
            shapes_profile(xpath_regex.as_deref())?,
            recursion,
        )?;
        Ok(ShaclChangeValidation::new(sarif, scope))
    }

    /// `shaclEntail(shapesTtl, dataNt, shapesBase?, importIris?, importDocuments?,
    /// shapesGraph?, maxTermGeneratingRounds?, maxGeneratedTerms?, maxStoredFacts?,
    /// maxJoinSteps?)` → a `ShaclEntailment`: `ntriples`, the materialized dataset as an
    /// N-Triples string (the base graph plus every inferred triple), and `diagnostics`, the
    /// shapes graph's mandatory diagnostics (a `ShaclDiagnostic` — `rule`, `shape` — per shape
    /// with an empty `sh:in` or `sh:xone` list). Call `.free()` on the result.
    ///
    /// Its parameters after `dataNt` are `shaclApplyRules`' in the same order: the shapes
    /// document's base, the import table, `shapesGraph`, then the four rule-evaluation
    /// limits.
    ///
    /// `shapesTtl` is a Turtle shapes graph; `dataNt` is an N-Triples data graph.
    /// Throws (rejects) if either graph fails to parse or if rule application fails.
    ///
    /// `shapesBase` carries the same meaning it does on
    /// [`shacl_validate_to_sarif`] — the shapes document's own base IRI, supplied by the
    /// host because a wasm guest has no retrieval IRI to derive one from.
    ///
    /// Nothing is dropped on the way out: the underlying writer is the graph-carrying
    /// canonical N-Quads serializer, and the output is N-Triples because BOTH inputs
    /// are single-graph syntaxes, not because a graph slot was discarded.
    ///
    /// `importIris` / `importDocuments` are the shapes graph's `owl:imports` table (see
    /// [`ShaclImportError`]): an imported document's rules run.
    ///
    /// `shapesGraph` is the shapes-graph IRI the SHACL rules see the shapes graph under, as
    /// [`shacl_apply_rules`] takes it: a `sh:SPARQLRule`'s `$shapesGraph` is pre-bound to it.
    /// A relative one resolves against `shapesBase`; omitted, `$shapesGraph` is an ordinary
    /// variable.
    ///
    /// `maxTermGeneratingRounds`, `maxGeneratedTerms`, `maxStoredFacts` and `maxJoinSteps`
    /// (each a `bigint`) are the four rule-evaluation limits, exactly as
    /// [`shacl_apply_rules`] takes them and with the same defaults: the evaluation rounds that
    /// infer a term the graph did not hold (16384), the terms inferred beyond the input's
    /// (max(65536, 4 × N) for N distinct input terms), the facts the evaluation store may hold
    /// (131072 on this target) and the candidate solutions the rule bodies may enumerate
    /// (1048576). A run past one throws naming the limit, the numbers and the argument that
    /// raises it.
    shaclEntail: fn shacl_entail(
        shapes_ttl: String,
        data_nt: String,
        shapes_base: Option<String>,
        import_iris: Option<Vec<String>>,
        import_documents: Option<Vec<String>>,
        shapes_graph: Option<String>,
        max_term_generating_rounds: Option<u64>,
        max_generated_terms: Option<u64>,
        max_stored_facts: Option<u64>,
        max_join_steps: Option<u64>,
    ) selecting xpath_regex coordinates(now, entropy_seed) as coordinates
        canonical(canonical_search, control, cancel)
        -> Result<ShaclEntailment, XPathValidationError> => Entail, entail / entail
    {
        entail_to_ntriples_impl(
            &shapes_ttl,
            shapes_base.as_deref(),
            &data_nt,
            import_iris.as_deref().unwrap_or_default(),
            import_documents.as_deref().unwrap_or_default(),
            shapes_graph.as_deref(),
            purrdf_validate::RuleLimits {
                max_term_generating_rounds,
                max_generated_terms,
                max_stored_facts,
                max_join_steps,
            },
            shapes_profile(xpath_regex.as_deref())?,
            coordinates,
         control)
        .map(ShaclEntailment::from)
    }

    /// `shaclApplyRules(dataNt, shapesTtl?, srl?, shapesBase?, srlBase?, explain?, importIris?,
    /// importDocuments?, shapesGraph?, maxTermGeneratingRounds?, maxGeneratedTerms?,
    /// maxStoredFacts?, maxJoinSteps?)` → a `ShaclRulesInference`.
    ///
    /// The import table, then `shapesGraph`, then the four rule-evaluation limits in the order
    /// `shaclEntail` takes them: the two SHACL rule entry points spell their shared parameters
    /// in one order, so a caller moving between them moves no argument.
    ///
    /// Runs exactly one rule source over the N-Triples data graph: the SHACL 1.2 rules of the
    /// Turtle shapes graph `shapesTtl` (its default rule set), or the SPARQL 1.2 RL rule set
    /// `srl`. Naming neither or both throws. `shapesBase` / `srlBase` are the documents' base
    /// IRIs — a guest has no retrieval IRI to derive one from.
    ///
    /// `maxTermGeneratingRounds` (a `bigint`) bounds the evaluation rounds that infer a term
    /// the graph did not hold (default 16384), and `maxGeneratedTerms` (a `bigint`) the terms
    /// inferred beyond the input's (default max(65536, 4 × N) for N distinct input terms). A
    /// run past either throws naming the limit, the numbers, the rules that inferred a new
    /// term last, and the argument that raises it.
    ///
    /// `maxStoredFacts` (a `bigint`) bounds the facts the evaluation store may hold — the data
    /// graph, a rule set's data and every inferred triple — and `maxJoinSteps` (a `bigint`)
    /// the candidate solutions the rule bodies may enumerate. Omitted, each is this target's
    /// default: 131072 facts and 1048576 join steps, sized for one WebAssembly linear memory
    /// (a native build's defaults are 4194304 and 1048576). A run past either throws naming
    /// the limit, the numbers and the argument that raises it.
    ///
    /// `importIris` / `importDocuments` are the rule source's import table: the shapes graph's
    /// `owl:imports` table (Turtle documents, see [`ShaclImportError`]) beside `shapesTtl`, the
    /// rule set's `IMPORTS` table (SPARQL 1.2 RL texts) beside `srl`, followed transitively. An
    /// imported document's rules run. An import no entry supplies, and an entry the import
    /// closure never names, throw.
    ///
    /// `shapesGraph` is the shapes-graph IRI the SHACL rules see the shapes graph under, as
    /// `purrdf rules --shapes-graph` names it: a `sh:SPARQLRule`'s `$shapesGraph` is pre-bound
    /// to it and `GRAPH $shapesGraph { … }` reads the shapes graph. A relative one resolves
    /// against `shapesBase`; omitted, `$shapesGraph` is an ordinary variable. Naming one beside
    /// `srl` throws: a SPARQL 1.2 RL rule set has no shapes graph.
    ///
    /// Throws on a document that does not parse, an ill-formed or unstratifiable rule set, a
    /// rule failing during execution, and a passed evaluation limit; rejects with a
    /// [`ShaclImportError`] when the shapes graph's `owl:imports` closure is not in hand. Call
    /// `.free()` on the result.
    shaclApplyRules: fn shacl_apply_rules(
        data_nt: String,
        shapes_ttl: Option<String>,
        srl: Option<String>,
        shapes_base: Option<String>,
        srl_base: Option<String>,
        explain: Option<bool>,
        import_iris: Option<Vec<String>>,
        import_documents: Option<Vec<String>>,
        shapes_graph: Option<String>,
        max_term_generating_rounds: Option<u64>,
        max_generated_terms: Option<u64>,
        max_stored_facts: Option<u64>,
        max_join_steps: Option<u64>,
    ) selecting xpath_regex coordinates(now, entropy_seed) as coordinates
        -> Result<ShaclRulesInference, XPathValidationError> => ApplyRules, applyRules / apply_rules
    {
        let profile = shapes_profile(xpath_regex.as_deref())?;
        let imports = shapes_import_pairs(
            import_iris.as_deref().unwrap_or_default(),
            import_documents.as_deref().unwrap_or_default(),
        )?;
        apply_rules_impl(&purrdf_validate::RulesRequest {
            data_nt: &data_nt,
            shapes_ttl: shapes_ttl.as_deref(),
            shapes_base: shapes_base.as_deref(),
            shapes_graph: shapes_graph.as_deref(),
            imports: &imports,
            srl: srl.as_deref(),
            srl_base: srl_base.as_deref(),
            explain: explain.unwrap_or(false),
            max_term_generating_rounds,
            max_generated_terms,
            max_stored_facts,
            max_join_steps,
            host: purrdf_validate::RulesHost::Wasm,
        }, profile, coordinates)
        .map(ShaclRulesInference::from)
    }

    /// `shaclEvalNodeExpr(shapesTtl, dataNt, expr, focus, scope?, shapesBase?, importIris?,
    /// importDocuments?, exprAt?, exprVia?, exprTurtle?)` → a `ShaclNodeExprOutcome`:
    /// `outputs`, the output nodes as an array of N-Triples 1.2 terms in the order the
    /// expression's sequence semantics define, and `diagnostics`, the shapes graph's mandatory
    /// diagnostics (`{ rule, shape }` per shape with an empty `sh:in` or `sh:xone` list). Call
    /// `.free()` on the result.
    ///
    /// Evaluates ONE node expression of the Turtle shapes graph — SHACL 1.2 Node Expressions'
    /// `evalExpr(expr, focusGraph, focusNode, scope)` — against a focus node of the
    /// N-Triples data graph. The expression is named exactly one way: `expr` is an absolute
    /// IRI or `"_:label"` for a blank node the shapes document labels so; or `expr` is
    /// `undefined` and `exprAt` names a node and `exprVia` the predicate IRIs a walk from it
    /// follows, each step reaching exactly one value (how an anonymous `[ … ]` expression is
    /// named); or `expr` is `undefined` and `exprTurtle` is the expression as a Turtle
    /// document, read under the shapes document's prefixes and base, whose one root blank node
    /// is the expression. None or several selectors, a walk step reaching no value or several,
    /// and an inline document without exactly one root throw. `focus` is an absolute IRI or
    /// any N-Triples term; `scope` is
    /// an array of `"NAME=TERM"` bindings read by `shnex:var "NAME"`, the term spelled as
    /// `focus` is. Throws on a label the shapes document never wrote, a binding named
    /// `focusNode` or bound twice (neither could ever be read), and any parse or evaluation
    /// failure. `importIris` / `importDocuments` are the shapes graph's `owl:imports` table
    /// (see [`ShaclImportError`]); an imported document's functions and shapes are in scope.
    shaclEvalNodeExpr: fn shacl_eval_node_expr(
        shapes_ttl: String,
        data_nt: String,
        expr: Option<String>,
        focus: String,
        scope: Option<Vec<String>>,
        shapes_base: Option<String>,
        import_iris: Option<Vec<String>>,
        import_documents: Option<Vec<String>>,
        expr_at: Option<String>,
        expr_via: Option<Vec<String>>,
        expr_turtle: Option<String>,
    ) selecting xpath_regex -> Result<ShaclNodeExprOutcome, XPathValidationError> => EvalNodeExpr, evalNodeExpr / eval_node_expr
    {
        eval_node_expr_impl(
            &shapes_ttl,
            shapes_base.as_deref(),
            &data_nt,
            ExprInputs {
                expr: expr.as_deref(),
                at: expr_at.as_deref(),
                via: expr_via.as_deref().unwrap_or_default(),
                turtle: expr_turtle.as_deref(),
            },
            &focus,
            scope.as_deref().unwrap_or_default(),
            import_iris.as_deref().unwrap_or_default(),
            import_documents.as_deref().unwrap_or_default(),
            shapes_profile(xpath_regex.as_deref())?,
        )
        .map(|outcome| ShaclNodeExprOutcome {
            diagnostics: diagnostic_values(&outcome.diagnostics),
            outputs: outcome.outputs,
        })
    }

    /// `shaclProductValidateToSarif(product, dataNt, xpathRegex?)` → a SARIF 2.1.0 JSON
    /// string.
    ///
    /// The point of a product: restore the preparation instead of re-parsing the shapes
    /// graph, then validate. The verdict is the identical one
    /// [`shacl_validate_to_sarif`] reaches over the shapes document the product was packed
    /// from — the same engine entry point runs, over the same restored `Shapes`.
    ///
    /// Admission runs first and in full: the container's framing, every section digest,
    /// the whole-container digest, then the product's stage id, profile and complete input
    /// binding, all before a single focus node is resolved. A product prepared under a
    /// different prefix map, base, vocabulary or registry is REFUSED rather than validated
    /// into a report about a shapes graph nobody asked for.
    ///
    /// `xpathRegex` selects the dated pattern law exactly as [`shacl_validate_to_sarif`]
    /// takes it; the product itself is unchanged by the selection. The same holds for the
    /// three other product entries.
    ///
    /// Rejects with a [`ShaclProductRefusal`]; call `.free()` on it when done. A malformed
    /// `dataNt`, a name that selects no law and a native resource refusal reject with
    /// `dimension === undefined`: none of them is an admission dimension of the product.
    shaclProductValidateToSarif: fn shacl_product_validate_to_sarif(
        product: Vec<u8>,
        data_nt: String,
    ) selecting xpath_regex recursion(recursion) -> Result<String, ShaclProductRefusal> => ProductValidateToSarif, productValidateToSarif / product_validate_to_sarif
    {
        product_validation_request(&product, &data_nt, None, false, xpath_regex.as_deref(), recursion)
    }

    /// `shaclProductValidateToSarifRebuild(product, dataNt, xpathRegex?)` → a SARIF 2.1.0 JSON
    /// string, restoring the preparation by RE-DERIVING it from the shapes dataset the
    /// product carries rather than admitting its memo.
    ///
    /// The forward-compatibility path: [`shacl_product_validate_to_sarif`] refuses a
    /// product whose stage id this guest does not know with `dimension ===
    /// "stage-id"`, and this is the remedy it names. No RDF text is parsed and no
    /// file is read — the dataset travels inside the product under the envelope's
    /// own digests, and this re-derives the shapes graph from it.
    ///
    /// Also correct, and does the identical work, over a CURRENT product whose stage
    /// id this guest already knows: rebuilding re-derives from the SAME carried
    /// dataset [`shacl_product_validate_to_sarif`] restores a memo of, so the two
    /// reach the byte-identical report. This function is a second DOOR onto one
    /// product, never a second, divergent answer.
    ///
    /// Rejects with a [`ShaclProductRefusal`]; call `.free()` on it when done. A
    /// malformed `dataNt` rejects with `dimension === undefined`, for the same
    /// reason [`shacl_product_validate_to_sarif`] does.
    shaclProductValidateToSarifRebuild: fn shacl_product_validate_to_sarif_rebuild(
        product: Vec<u8>,
        data_nt: String,
    ) selecting xpath_regex recursion(recursion) -> Result<String, ShaclProductRefusal> => ProductValidateToSarifRebuild, productValidateToSarifRebuild / product_validate_to_sarif_rebuild
    {
        product_validation_request(&product, &data_nt, None, true, xpath_regex.as_deref(), recursion)
    }

    /// `shaclProductValidateToSarifExpecting(product, dataNt, expectIdentity, xpathRegex?)` → a SARIF
    /// 2.1.0 JSON string, but only from the product whose input binding is
    /// `expectIdentity`.
    ///
    /// Everything [`shacl_product_validate_to_sarif`] checks is a question about the
    /// executing guest — its build, its registries, its class analysis. None of them asks
    /// whether these are the bytes the host meant, because nothing in a product states
    /// which product was wanted. A host that fetches a product over the network, reads one
    /// out of a cache, or builds its path from a configuration string has no other way to
    /// say so, and admitting the wrong one produces a decided, well-formed SARIF log about
    /// a shapes graph nobody asked about.
    ///
    /// `expectIdentity` is the 64 hexadecimal digits `shaclProductExplain` prints on its
    /// `identity-digest` line — one spelling, readable off the artifact, so the selector
    /// can be pinned in a manifest beside the product it names.
    ///
    /// Rejects with a [`ShaclProductRefusal`]; call `.free()` on it when done. A product
    /// carrying a different binding rejects with `dimension === "shapes-graph"`; an
    /// `expectIdentity` that is not 64 hexadecimal digits rejects with
    /// `dimension === undefined`, because no product was ever inspected.
    shaclProductValidateToSarifExpecting: fn shacl_product_validate_to_sarif_expecting(
        product: Vec<u8>,
        data_nt: String,
        expect_identity: String,
    ) selecting xpath_regex recursion(recursion) -> Result<String, ShaclProductRefusal> => ProductValidateToSarifExpecting, productValidateToSarifExpecting / product_validate_to_sarif_expecting
    {
        product_validation_request(&product, &data_nt, Some(&expect_identity), false, xpath_regex.as_deref(), recursion)
    }

    /// `shaclProductValidateToSarifRebuildExpecting(product, dataNt, expectIdentity,
    /// xpathRegex?)` →
    /// a SARIF 2.1.0 JSON string, restoring the preparation by RE-DERIVING it from
    /// the shapes dataset the product carries rather than admitting its memo, but
    /// only from the product whose input binding is `expectIdentity`.
    ///
    /// The bound twin of [`shacl_product_validate_to_sarif_rebuild`], for the same
    /// reason [`shacl_product_validate_to_sarif_expecting`] exists beside
    /// [`shacl_product_validate_to_sarif`]: the forward-compatibility rescue is not
    /// a reason to stop asking *is this the product the host meant?* — a product
    /// fetched over the network or read out of a cache under a stage id this guest
    /// does not recognize is still just bytes that could be the wrong ones. The
    /// 32-byte comparison runs FIRST, ahead of the re-derivation, exactly as it does
    /// on [`shacl_product_validate_to_sarif_expecting`].
    ///
    /// `expectIdentity` carries the same meaning it does on
    /// [`shacl_product_validate_to_sarif_expecting`] — the 64 hexadecimal digits
    /// `shaclProductExplain` prints on its `identity-digest` line.
    ///
    /// Rejects with a [`ShaclProductRefusal`]; call `.free()` on it when done. A
    /// product carrying a different binding rejects with `dimension ===
    /// "shapes-graph"`; an `expectIdentity` that is not 64 hexadecimal digits
    /// rejects with `dimension === undefined`, because no product was ever
    /// inspected.
    shaclProductValidateToSarifRebuildExpecting: fn shacl_product_validate_to_sarif_rebuild_expecting(
        product: Vec<u8>,
        data_nt: String,
        expect_identity: String,
    ) selecting xpath_regex recursion(recursion) -> Result<String, ShaclProductRefusal> => ProductValidateToSarifRebuildExpecting, productValidateToSarifRebuildExpecting / product_validate_to_sarif_rebuild_expecting
    {
        product_validation_request(&product, &data_nt, Some(&expect_identity), true, xpath_regex.as_deref(), recursion)
    }
}

/// What a SHACL entry answers, as its synchronous entry returns it and as a job keeps it.
trait ShaclAnswer {
    /// The job's outcome holding this answer.
    fn into_outcome(self) -> JobOutcome;
}

impl ShaclAnswer for String {
    fn into_outcome(self) -> JobOutcome {
        JobOutcome::Raw(self)
    }
}

impl ShaclAnswer for ShaclChangeValidation {
    fn into_outcome(self) -> JobOutcome {
        JobOutcome::ShaclChange(self)
    }
}

impl ShaclAnswer for ShaclEntailment {
    fn into_outcome(self) -> JobOutcome {
        JobOutcome::ShaclEntailment(self)
    }
}

impl ShaclAnswer for ShaclRulesInference {
    fn into_outcome(self) -> JobOutcome {
        JobOutcome::ShaclRules(self)
    }
}

impl ShaclAnswer for ShaclNodeExprOutcome {
    fn into_outcome(self) -> JobOutcome {
        JobOutcome::ShaclNodeExpr(self)
    }
}

/// Why a SHACL entry refused, as its synchronous entry throws it and as a job keeps it.
trait ShaclFailure {
    /// The value the synchronous entry throws.
    fn into_rejection(self) -> JsValue;
    /// The job's outcome: a refusal kept as the class the synchronous entry throws, or
    /// the job's error in the synchronous entry's words.
    fn into_outcome(self) -> JobOutcome;
}

fn outcome_with_rule_receipt(outcome: JobOutcome, receipt: String) -> JobOutcome {
    match outcome {
        JobOutcome::Failed(error) => JobOutcome::Failed(error.with_execution_receipt(receipt)),
        JobOutcome::Refused(refusal) => {
            JobOutcome::Refused(ShaclRefusal::Execution(Box::new(refusal), receipt))
        }
        other => other,
    }
}

impl ShaclFailure for ShapesError {
    fn into_rejection(self) -> JsValue {
        shapes_rejection(self)
    }

    fn into_outcome(self) -> JobOutcome {
        match self {
            Self::ImportArrays(cause) => JobOutcome::Failed(JobError::diagnostic_message(
                purrdf_validate::native_error::diagnostic(SHACL_CODE, cause, cause.storage_error()),
            )),
            Self::ScopeBinding(cause) => JobOutcome::Failed(JobError::diagnostic_message(
                purrdf_validate::native_error::diagnostic(SHACL_CODE, cause, None),
            )),
            Self::RuleExecution(error) => {
                let receipt =
                    purrdf_validate::query::rule_execution_receipt_json(&error.coordinates);
                let outcome = match error.into_cause() {
                    purrdf_shapes::rules::RulesError::Shapes(cause) => cause.into_outcome(),
                    cause => JobOutcome::Failed(JobError::diagnostic_message(
                        purrdf_validate::native_error::diagnostic(SHACL_CODE, cause, None),
                    )),
                };
                outcome_with_rule_receipt(outcome, receipt)
            }
            Self::Storage(error) => JobOutcome::Failed(JobError::diagnostic(error.into())),
            Self::Imports(error) => match ShaclImportError::capture(&error) {
                Ok(error) => JobOutcome::Refused(ShaclRefusal::Import(error)),
                Err(cause) => JobOutcome::Failed(JobError::diagnostic(cause)),
            },
            other => JobOutcome::Failed(JobError::diagnostic_message(
                purrdf_validate::native_error::diagnostic(SHACL_CODE, other, None),
            )),
        }
    }
}

impl ShaclFailure for purrdf_shapes::report::CompleteValidationError {
    fn into_rejection(self) -> JsValue {
        match self {
            Self::Shapes(error) => shapes_rejection(error),
            Self::RuleExecution { cause, coordinates } => {
                crate::operation::attach_execution_receipt(
                    cause.into_rejection(),
                    &purrdf_validate::query::rule_execution_receipt_json(&coordinates),
                )
            }
            other => crate::operation::native_diagnostic_to_js_with_message(
                purrdf_validate::native_error::diagnostic(SHACL_CODE, other, None),
            ),
        }
    }

    fn into_outcome(self) -> JobOutcome {
        match self {
            Self::Shapes(error) => error.into_outcome(),
            Self::RuleExecution { cause, coordinates } => outcome_with_rule_receipt(
                cause.into_outcome(),
                purrdf_validate::query::rule_execution_receipt_json(&coordinates),
            ),
            other => JobOutcome::Failed(JobError::diagnostic_message(
                purrdf_validate::native_error::diagnostic(SHACL_CODE, other, None),
            )),
        }
    }
}

impl ShaclFailure for XPathValidationError {
    /// A shapes error keeps its own rejection; a native XPath resource refusal is an
    /// `Error` carrying its resource's code, as a SPARQL entry's is; any other failure is
    /// the plain `Error` it always was.
    fn into_rejection(self) -> JsValue {
        match self {
            Self::RuleExecution { cause, coordinates } => {
                crate::operation::attach_execution_receipt(
                    cause.into_rejection(),
                    &purrdf_validate::query::rule_execution_receipt_json(&coordinates),
                )
            }
            Self::Shapes(error) => shapes_rejection(error),
            other => {
                let code = selected_refusal_code(&other).unwrap_or(SHACL_CODE);
                crate::operation::native_diagnostic_to_js_with_message(
                    purrdf_validate::native_error::diagnostic(code, other, None),
                )
            }
        }
    }

    /// A shapes error keeps its own outcome; any other failure is the job's error under
    /// its resource's code when it is a native XPath resource refusal, and under
    /// [`SHACL_CODE`] otherwise.
    fn into_outcome(self) -> JobOutcome {
        match self {
            Self::RuleExecution { cause, coordinates } => outcome_with_rule_receipt(
                cause.into_outcome(),
                purrdf_validate::query::rule_execution_receipt_json(&coordinates),
            ),
            Self::Shapes(error) => error.into_outcome(),
            other => JobOutcome::Failed(JobError::diagnostic_message(
                purrdf_validate::native_error::diagnostic(
                    selected_refusal_code(&other).unwrap_or(SHACL_CODE),
                    other,
                    None,
                ),
            )),
        }
    }
}

impl ShaclFailure for ShaclProductRefusal {
    fn into_rejection(self) -> JsValue {
        self.into()
    }

    fn into_outcome(self) -> JobOutcome {
        JobOutcome::Refused(ShaclRefusal::Product(self))
    }
}

impl purrdf_hash::error::StructuredError for ShaclImportError {
    purrdf_hash::error_visit! {
        @record self { native, kind, iris, message } => "shacl-import" {
            "native" => Cause(&self.native),
            "kind" => Code(&self.kind),
            "iris" => List(self.iris.iter().map(|iri| purrdf_hash::error::ErrorValue::Iri(iri))),
            "message" => Message(&self.message),
        }
    }
}

impl purrdf_hash::error::StructuredError for ShaclProductRefusal {
    purrdf_hash::error_visit! {
        @record self { dimension, code, message, native } => "shacl-product" {
            "dimension" => Value(self.dimension.as_deref().map_or(
                purrdf_hash::error::ErrorValue::Absent,
                purrdf_hash::error::ErrorValue::Code,
            )),
            "code" => Value(self.code.as_deref().map_or(
                purrdf_hash::error::ErrorValue::Absent,
                purrdf_hash::error::ErrorValue::Code,
            )),
            "message" => Message(&self.message),
            "native" => Value(self.native.as_deref().map_or(
                purrdf_hash::error::ErrorValue::Absent,
                |cause| purrdf_hash::error::ErrorValue::Cause(cause),
            )),
        }
    }
}

impl purrdf_hash::error::StructuredError for ShaclRefusal {
    purrdf_hash::error_visit! {
        Product(cause) => "shacl-refusal-product" { "cause" => Cause(cause) },
        Import(cause) => "shacl-refusal-import" { "cause" => Cause(cause) },
        Execution(original, receipt) => "shacl-refusal-execution" {
            "original" => Cause(&**original),
            "execution_receipt" => Text(receipt),
        },
        Canonical(original, json) => "shacl-refusal-canonical" {
            "original" => Cause(&**original),
            "canonicalization_json" => Text(json),
        },
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use purrdf_lex::json;

    #[test]
    fn shapes_storage_outcome_retains_exact_diagnostic() {
        use purrdf_lex::allocation::{CapacityError, CapacitySpace, StorageError};

        for cause in [
            StorageError::Capacity(CapacityError::new(
                CapacitySpace::GlobalTerms,
                u128::MAX,
                u128::from(u64::MAX) + 1,
            )),
            StorageError::AllocationFailed,
            StorageError::AdmissionFailed,
        ] {
            let diagnostic = purrdf_core::RdfDiagnostic::from(cause);
            for outcome in [
                ShapesError::Storage(cause).into_outcome(),
                XPathValidationError::Shapes(ShapesError::Storage(cause)).into_outcome(),
            ] {
                let JobOutcome::Failed(error) = outcome else {
                    panic!("storage refusal must remain a failed operation");
                };
                assert_eq!(error.code(), diagnostic.code);
                assert_eq!(error.rendered(), diagnostic.to_string());
                assert_eq!(
                    error.diagnostic_json().unwrap(),
                    diagnostic.to_json().to_string()
                );
                assert!(error.presentation_json().is_none());
            }
        }
        assert_eq!(
            JobError::message(SHACL_CODE, "invalid shapes")
                .diagnostic_json()
                .unwrap(),
            purrdf_core::RdfDiagnostic::error(SHACL_CODE, "invalid shapes")
                .to_json()
                .to_string()
        );
    }

    #[cfg(target_arch = "wasm32")]
    #[test]
    fn storage_rejections_keep_the_javascript_capacity_record() {
        use crate::host::reflect_get;
        use purrdf_lex::allocation::{CapacityError, CapacitySpace, StorageError};

        let cause = StorageError::Capacity(CapacityError::new(
            CapacitySpace::GlobalTerms,
            u128::MAX,
            u128::from(u64::MAX) + 1,
        ));
        let diagnostic = purrdf_core::RdfDiagnostic::from(cause);
        for error in [
            shapes_rejection(ShapesError::Storage(cause)),
            XPathValidationError::Shapes(ShapesError::Storage(cause)).into_rejection(),
            crate::dataset::diag_to_err(&diagnostic),
        ] {
            assert_eq!(
                reflect_get(&error, "code").unwrap().as_string().as_deref(),
                Some(diagnostic.code.as_str())
            );
            let record = reflect_get(&error, "diagnostic").unwrap();
            let capacity = reflect_get(&record, "capacity").unwrap();
            for (key, expected) in [
                ("space", "rdf-global-terms".to_owned()),
                ("attempted", u128::MAX.to_string()),
                ("limit", (u128::from(u64::MAX) + 1).to_string()),
            ] {
                assert_eq!(
                    reflect_get(&capacity, key).unwrap().as_string(),
                    Some(expected)
                );
            }
            assert!(reflect_get(&error, "presentation").unwrap().is_undefined());
        }
    }

    const SHAPES: &str = "@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
        @prefix ex: <http://example.org/> .\n\
        @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n\
        ex:PersonShape a sh:NodeShape ;\n\
          sh:targetClass ex:Person ;\n\
          sh:property [ sh:path ex:age ; sh:datatype xsd:integer ] .\n";

    const DATA: &str = "<http://example.org/alice> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.org/Person> .\n\
        <http://example.org/alice> <http://example.org/age> \"nope\" .\n";

    /// A shapes graph whose `owl:imports` is not in the table is refused as the import
    /// class: the kind label, the IRIs and the engine's message stay fields, and the
    /// same graph with its import supplied validates.
    #[test]
    fn an_unresolved_owl_import_is_refused_as_the_import_class_with_its_iris() {
        use purrdf_hash::error::ErrorValue;
        use purrdf_testkit::error_capture::{Capture, Event};
        const MISSING: &str = "http://example.org/missing";
        let shapes = format!(
            "@prefix owl: <http://www.w3.org/2002/07/owl#> .\n\
             <http://example.org/shapes> a owl:Ontology ; owl:imports <{MISSING}> .\n{SHAPES}"
        );
        let error = validate_to_sarif_impl(&shapes, None, DATA, None, &[], &[], None)
            .expect_err("the import is not in the table");
        let JobOutcome::Refused(refusal) = error.into_outcome() else {
            panic!("an import refusal is kept as a refusal, not flattened into a failure");
        };
        let seen = Capture::read(&refusal);
        assert_eq!(seen.code, "shacl-refusal-import");
        let import = seen.child("cause");
        assert_eq!(import.code, "shacl-import");
        assert!(matches!(
            import.field("kind"),
            ErrorValue::Code("unresolved-import")
        ));
        assert!(
            import
                .events
                .iter()
                .any(|event| matches!(event, Event::Value(None, ErrorValue::Iri(MISSING)))),
            "the unresolved IRI is a list entry: {:?}",
            import.events
        );
        assert!(
            matches!(import.field("message"), ErrorValue::Message(text) if text.contains(MISSING))
        );
        assert_eq!(import.child("native").code, "job");

        let document = format!("<{MISSING}> a <http://www.w3.org/2002/07/owl#Ontology> .\n");
        validate_to_sarif_impl(
            &shapes,
            None,
            DATA,
            None,
            &[MISSING.to_owned()],
            &[document],
            None,
        )
        .expect("the import table resolves the closure");
    }

    /// A product request over a document that is not Turtle is refused before any
    /// admission dimension applies: the product class keeps an absent dimension and
    /// code beside the message, and a valid shapes graph packs.
    #[test]
    fn a_product_request_over_malformed_shapes_is_refused_as_the_product_class() {
        use purrdf_hash::error::ErrorValue;
        use purrdf_testkit::error_capture::Capture;
        let mut control =
            purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None);
        let packed = pack_product_request(SHAPES, None, &[], &[], None, None, &mut control);
        assert!(packed.is_ok(), "a valid shapes graph packs");
        let refusal = pack_product_request(
            "this is not turtle",
            None,
            &[],
            &[],
            None,
            None,
            &mut control,
        )
        .expect_err("the document is not a shapes graph");
        let JobOutcome::Refused(refused) = ShaclProductRefusal::from(refusal).into_outcome() else {
            panic!("a product refusal is kept as a refusal");
        };
        let seen = Capture::read(&refused);
        assert_eq!(seen.code, "shacl-refusal-product");
        let product = seen.child("cause");
        assert_eq!(product.code, "shacl-product");
        assert!(matches!(product.field("dimension"), ErrorValue::Absent));
        assert!(matches!(product.field("code"), ErrorValue::Absent));
        assert!(matches!(product.field("message"), ErrorValue::Message(text) if !text.is_empty()));
    }

    #[test]
    fn validate_emits_sarif_2_1_0() {
        let sarif = validate_to_sarif_impl(SHAPES, None, DATA, None, &[], &[], None)
            .expect("sarif produced");
        assert!(sarif.contains("\"version\": \"2.1.0\""));
        assert!(sarif.contains("\"level\": \"error\""));
    }

    /// The conformance-disallow set reaches the validation: a Warning-only
    /// graph does not conform under the default set, conforms under
    /// {sh:Violation}, and an empty set or a non-IRI is an error.
    #[test]
    fn wasm_validate_subclass_of_in_shapes_graph() {
        // A class target reached only through the shapes graph's rdfs:subClassOf fires
        // with the parameter and not without it; the control, a direct instance of the
        // target class, fires both ways.
        let shapes = "@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
            @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .\n\
            @prefix ex: <http://example.org/> .\n\
            ex:Student rdfs:subClassOf ex:Person .\n\
            ex:PersonShape a sh:NodeShape ; sh:targetClass ex:Person ;\n\
              sh:property [ sh:path ex:name ; sh:minCount 1 ] .\n";
        let data = "<http://example.org/alice> \
            <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.org/Student> .\n\
            <http://example.org/bob> \
            <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.org/Person> .\n";
        let run = |on: bool| {
            validate_to_sarif_with_options_impl(
                shapes,
                None,
                data,
                None,
                &[],
                &[],
                None,
                on,
                None,
                None,
                None,
            )
            .expect("validates")
        };
        let off = run(false);
        assert!(off.contains("http://example.org/bob"), "{off}");
        assert!(!off.contains("http://example.org/alice"), "{off}");
        let on = run(true);
        assert!(on.contains("http://example.org/bob"), "{on}");
        assert!(on.contains("http://example.org/alice"), "{on}");
    }

    #[test]
    fn wasm_validate_conformance_disallows() {
        let shapes = SHAPES.replace(
            "sh:path ex:age ;",
            "sh:path ex:age ; sh:severity sh:Warning ;",
        );
        let conforms = |disallows: Option<&[String]>| -> json::Value {
            let sarif = validate_to_sarif_impl(&shapes, None, DATA, disallows, &[], &[], None)
                .expect("sarif produced");
            let log: json::Value = json::read(&sarif).expect("json");
            log["runs"][0]["properties"]["shaclConforms"].clone()
        };
        assert_eq!(conforms(None), json::Value::Bool(false));
        let violation = ["http://www.w3.org/ns/shacl#Violation".to_owned()];
        assert_eq!(conforms(Some(&violation)), json::Value::Bool(true));
        assert!(validate_to_sarif_impl(&shapes, None, DATA, Some(&[]), &[], &[], None).is_err());
        assert!(
            validate_to_sarif_impl(
                &shapes,
                None,
                DATA,
                Some(&["Violation".to_owned()]),
                &[],
                &[],
                None
            )
            .is_err()
        );
    }

    /// A vendored SHACL 1.2 suite file's text.
    fn suite(relative: &str) -> String {
        std::fs::read_to_string(format!(
            "{}/../../vectors/shacl12/tests/{relative}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .expect("the vendored suite file")
    }

    /// `shaclValidateToSarif` under the SHACL law `law` names, over a suite entry.
    fn validate_under(
        shapes: &str,
        data: &str,
        xpath: Option<Profile>,
        law: Option<&str>,
    ) -> Result<String, XPathValidationError> {
        validate_to_sarif_with_options_impl(
            shapes,
            Some("https://example.org/suite/entry.ttl"),
            data,
            None,
            &[],
            &[],
            None,
            false,
            xpath,
            requested_law(law, xpath)?,
            None,
        )
    }

    /// `pre-binding-009` (a `VALUES` over a variable that is not pre-bound): the compatibility
    /// law refuses the shapes graph at load; the editor's-draft law validates it.
    #[test]
    fn the_shacl_profile_separates_the_compatibility_law_from_the_editors_draft() {
        let shapes = suite("sparql/pre-binding/pre-binding-009.ttl");
        let data = concat!(
            "<http://example.com/ns#InvalidResource> <http://example.com/ns#property> \"forbidden\" .\n",
            "<http://example.com/ns#ValidResource1> <http://example.com/ns#property> \"fine\" .\n",
        );
        let refused = validate_under(&shapes, data, None, None).expect_err("compatibility law");
        assert!(
            refused.to_string().contains("VALUES is not allowed"),
            "{refused}"
        );
        let sarif = validate_under(&shapes, data, None, Some("shacl-ed-2026-10-16"))
            .expect("the editor's draft validates it");
        assert!(sarif.contains("InvalidResource"), "{sarif}");
        assert!(!sarif.contains("ValidResource1"), "{sarif}");
    }

    /// `prefixes-003` (a prefix reached through the version-IRI path): the working draft
    /// refuses the shapes graph at load; the editor's draft validates it.
    #[test]
    fn the_working_draft_refuses_what_the_editors_draft_validates() {
        let shapes = suite("sparql/node/prefixes-003.ttl");
        let data = "<http://example.com/ns#InvalidResource1> <http://example.com/ns#property> <http://test.com/ns#Value> .\n";
        let refused = validate_under(&shapes, data, None, Some("shacl-wd-2026-09-18"))
            .expect_err("working draft");
        assert!(
            refused.to_string().contains("undeclared prefix"),
            "{refused}"
        );
        let sarif = validate_under(&shapes, data, None, Some("shacl-ed-2026-10-16"))
            .expect("the editor's draft validates it");
        assert!(sarif.contains("InvalidResource1"), "{sarif}");
    }

    /// An id no law has is `complete_profile`'s `unsupported-profile` status, and a dated law
    /// refuses an XPath override of another law while accepting its own.
    #[test]
    fn an_unknown_shacl_profile_and_an_xpath_conflict_are_refused() {
        let shapes = suite("sparql/node/prefixes-003.ttl");
        let data = "<http://example.com/ns#InvalidResource1> <http://example.com/ns#property> <http://test.com/ns#Value> .\n";
        for unknown in ["shacl-ed-2026-10-17", "SHACL-ED-2026-10-16", ""] {
            let refused = validate_under(&shapes, data, None, Some(unknown)).expect_err(unknown);
            assert!(
                refused.to_string().contains("unsupported-profile"),
                "{refused}"
            );
        }
        let conflict = validate_under(
            &shapes,
            data,
            Some(Profile::Xpath20),
            Some("shacl-ed-2026-10-16"),
        )
        .expect_err("ED requires XPath 3.1");
        assert!(conflict.to_string().contains("requires"), "{conflict}");
        let same = validate_under(
            &shapes,
            data,
            Some(Profile::Xpath31),
            Some("shacl-ed-2026-10-16"),
        )
        .expect("ED with its own XPath law");
        assert!(same.contains("InvalidResource1"), "{same}");
    }

    #[test]
    fn malformed_shapes_is_an_error() {
        assert!(
            validate_to_sarif_impl("@@@ not turtle", None, DATA, None, &[], &[], None).is_err()
        );
    }

    /// A conforming base, so every violation a change test sees is the change's.
    const CHANGE_BASE: &str = "<http://example.org/alice> \
        <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.org/Person> .\n";

    /// The row that breaks it.
    const BAD_AGE: &str = "<http://example.org/alice> <http://example.org/age> \"nope\" .\n";

    /// The bounded arm: the change is validated, the scope says what the log is
    /// about, and the log is the one a full validation of the merged graph
    /// produces — a cheaper route to ONE answer, never a second answer.
    #[test]
    fn a_change_reaches_the_full_validations_own_log() {
        let (sarif, scope) = validate_changes_to_sarif_impl(
            SHAPES,
            None,
            CHANGE_BASE,
            Some(BAD_AGE),
            None,
            &[],
            &[],
            None,
            None,
            None,
        )
        .expect("the change validates");
        assert_eq!(scope.focus_nodes(), Some(1));
        assert!(scope.is_bounded());
        assert_eq!(
            sarif,
            validate_to_sarif_impl(
                SHAPES,
                None,
                &format!("{CHANGE_BASE}{BAD_AGE}"),
                None,
                &[],
                &[],
                None
            )
            .expect("full validation"),
        );

        // The retract half is a real half: taking the row back out restores
        // conformance through the same one call.
        let merged = format!("{CHANGE_BASE}{BAD_AGE}");
        let (sarif, scope) = validate_changes_to_sarif_impl(
            SHAPES,
            None,
            &merged,
            None,
            Some(BAD_AGE),
            &[],
            &[],
            None,
            None,
            None,
        )
        .expect("the retraction validates");
        assert!(scope.is_bounded());
        assert!(!sarif.contains("\"level\": \"error\""), "{sarif}");
    }

    /// The fallback arm, and the guest class that carries it: a shapes graph
    /// reading through query text validates EVERYTHING and says why.
    #[test]
    fn an_unbounded_footprint_is_reported_as_such_across_the_boundary() {
        const SPARQL_SHAPES: &str = "@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
            @prefix ex: <http://example.org/> .\n\
            ex:PersonShape a sh:NodeShape ;\n\
              sh:targetClass ex:Person ;\n\
              sh:sparql [ a sh:SPARQLConstraint ;\n\
                sh:message \"every person needs a name\" ;\n\
                sh:select \"\"\"SELECT $this WHERE { FILTER NOT EXISTS \
                  { $this <http://example.org/name> ?n } }\"\"\" ] .\n";
        let (sarif, scope) = validate_changes_to_sarif_impl(
            SPARQL_SHAPES,
            None,
            CHANGE_BASE,
            Some(BAD_AGE),
            None,
            &[],
            &[],
            None,
            None,
            None,
        )
        .expect("the change validates");
        let validation = ShaclChangeValidation { sarif, scope };

        assert!(!validation.bounded());
        assert_eq!(
            validation.focus_nodes(),
            None,
            "a fallback covers no COUNT: every focus node is not a number",
        );
        assert!(validation.reason().is_some_and(|reason| !reason.is_empty()));
        assert!(
            validation.sarif().contains("alice"),
            "the fallback validated the whole graph",
        );

        // The neighbouring BOUNDED case still reports a count and no reason.
        let (sarif, scope) = validate_changes_to_sarif_impl(
            SHAPES,
            None,
            CHANGE_BASE,
            Some(BAD_AGE),
            None,
            &[],
            &[],
            None,
            None,
            None,
        )
        .expect("the change validates");
        let bounded = ShaclChangeValidation { sarif, scope };
        assert!(bounded.bounded());
        assert_eq!(bounded.focus_nodes(), Some(1));
        assert_eq!(bounded.reason(), None);
    }

    #[test]
    fn a_malformed_change_document_is_an_error() {
        assert!(
            validate_changes_to_sarif_impl(
                SHAPES,
                None,
                CHANGE_BASE,
                Some("@@@ not n-triples"),
                None,
                &[],
                &[],
                None,
                None,
                None,
            )
            .is_err()
        );
        // The neighbouring VALID case still succeeds — a refusal is a claim too.
        validate_changes_to_sarif_impl(
            SHAPES,
            None,
            CHANGE_BASE,
            Some(BAD_AGE),
            None,
            &[],
            &[],
            None,
            None,
            None,
        )
        .expect("a well-formed change document still validates");
    }

    // A shapes graph with a `sh:TripleRule` that types every `ex:Person` as an
    // `ex:adult` — the entailment analogue of the SARIF validation fixtures.
    const RULE_SHAPES: &str = "@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
        @prefix ex: <http://example.org/> .\n\
        ex:PersonRule a sh:NodeShape ;\n\
          sh:targetClass ex:Person ;\n\
          sh:rule [ a sh:TripleRule ;\n\
            sh:subject sh:this ; sh:predicate ex:adult ; sh:object ex:yes ] .\n";

    const RULE_DATA: &str = "<http://example.org/alice> \
        <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.org/Person> .\n";

    #[test]
    fn entail_materializes_inferred_triple() {
        let nt_owner = entail_to_ntriples_impl(
            RULE_SHAPES,
            None,
            RULE_DATA,
            &[],
            &[],
            None,
            purrdf_validate::RuleLimits::default(),
            None,
            purrdf_validate::query::CoordinateInputs::default(),
            &mut purrdf_core::CanonicalizationControl::new(
                purrdf_core::SearchPolicy::Unlimited,
                None,
            ),
        )
        .expect("entailment produced")
        .ntriples;
        let nt = nt_owner.nquads();
        assert!(nt.contains(
            "<http://example.org/alice> <http://example.org/adult> <http://example.org/yes> ."
        ));
        // The base fact survives into the materialized dataset.
        assert!(nt.contains(
            "<http://example.org/alice> \
             <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.org/Person> ."
        ));
    }

    #[test]
    fn entail_malformed_shapes_is_an_error() {
        assert!(
            entail_to_ntriples_impl(
                "@@@ not turtle",
                None,
                RULE_DATA,
                &[],
                &[],
                None,
                purrdf_validate::RuleLimits::default(),
                None,
                purrdf_validate::query::CoordinateInputs::default(),
                &mut purrdf_core::CanonicalizationControl::new(
                    purrdf_core::SearchPolicy::Unlimited,
                    None
                )
            )
            .is_err()
        );
    }

    #[test]
    fn a_product_round_trips_and_reaches_the_same_verdict() {
        let product = pack_product_impl(
            SHAPES,
            None,
            &[],
            &[],
            None,
            &mut purrdf_core::CanonicalizationControl::new(
                purrdf_core::SearchPolicy::Unlimited,
                None,
            ),
        )
        .expect("product packed");
        product_certify_impl(
            &product,
            &mut purrdf_core::CanonicalizationControl::new(
                purrdf_core::SearchPolicy::Unlimited,
                None,
            ),
        )
        .expect("certified");
        assert!(
            product_explain_impl(&product)
                .expect("explained")
                .contains("stage-known true\n")
        );

        // Restoring the product and parsing the shapes graph are two routes to ONE
        // verdict, which is the property a cache is only allowed to have.
        let via_product = product_validate_impl(&product, DATA).expect("validated via product");
        let via_document = validate_to_sarif_impl(SHAPES, None, DATA, None, &[], &[], None)
            .expect("validated directly");
        assert_eq!(via_product, via_document);

        // Rebuilding a CURRENT product reaches the byte-identical verdict too: the
        // forward-compatibility door must not be a second, divergent answer.
        let via_rebuild =
            product_validate_rebuild_impl(&product, DATA).expect("rebuilt via product");
        assert_eq!(via_rebuild, via_product);
    }

    #[test]
    fn a_refused_product_keeps_its_dimension_across_the_boundary() {
        let mut wrong_magic = pack_product_impl(
            SHAPES,
            None,
            &[],
            &[],
            None,
            &mut purrdf_core::CanonicalizationControl::new(
                purrdf_core::SearchPolicy::Unlimited,
                None,
            ),
        )
        .expect("product packed");
        wrong_magic[0] = b'X';

        let refusal = ShaclProductRefusal::from(
            product_validate_impl(&wrong_magic, DATA).expect_err("a foreign magic is refused"),
        );
        assert_eq!(refusal.dimension().as_deref(), Some("magic"));
        let fields = refusal.native_cause_json().unwrap().unwrap();
        assert!(fields.contains("shacl-product-admission"));
        assert!(fields.contains("shapes-product-refused"));
        assert!(refusal.to_js_string().starts_with("magic: "));
        // The prose is carried WITHOUT the label doubled into it.
        assert!(!refusal.message().starts_with("magic: "));

        // A DATA graph that does not parse never reached the admission boundary, so
        // it truthfully names no dimension rather than borrowing one.
        let product = pack_product_impl(
            SHAPES,
            None,
            &[],
            &[],
            None,
            &mut purrdf_core::CanonicalizationControl::new(
                purrdf_core::SearchPolicy::Unlimited,
                None,
            ),
        )
        .expect("product packed");
        let data_refusal = ShaclProductRefusal::from(
            product_validate_impl(&product, "@@@ not n-triples").expect_err("refused"),
        );
        assert_eq!(data_refusal.dimension(), None);

        // The neighbouring VALID case still succeeds — a refusal is a claim too.
        product_validate_impl(&product, DATA).expect("the unmodified product still validates");
    }

    /// A second shapes graph over different classes, so the two products genuinely
    /// carry two input bindings.
    const OTHER_SHAPES: &str = "@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
        @prefix ex: <http://example.org/> .\n\
        ex:WidgetShape a sh:NodeShape ;\n\
          sh:targetClass ex:Widget ;\n\
          sh:property [ sh:path ex:maker ; sh:minCount 1 ] .\n";

    /// The `identity-digest` a product renders — read the way a JavaScript host reads
    /// it, out of `shaclProductExplain`'s own text.
    fn rendered_selector(product: &[u8]) -> String {
        product_explain_impl(product)
            .expect("explained")
            .lines()
            .find_map(|line| line.strip_prefix("identity-digest ").map(ToOwned::to_owned))
            .expect("the rendering carries an identity digest")
    }

    #[test]
    fn a_product_that_is_not_the_expected_one_is_refused_across_the_boundary() {
        let held = pack_product_impl(
            SHAPES,
            None,
            &[],
            &[],
            None,
            &mut purrdf_core::CanonicalizationControl::new(
                purrdf_core::SearchPolicy::Unlimited,
                None,
            ),
        )
        .expect("product packed");
        let wanted = rendered_selector(
            &pack_product_impl(
                OTHER_SHAPES,
                None,
                &[],
                &[],
                None,
                &mut purrdf_core::CanonicalizationControl::new(
                    purrdf_core::SearchPolicy::Unlimited,
                    None,
                ),
            )
            .expect("packed"),
        );
        assert_ne!(wanted, rendered_selector(&held));

        let refusal = product_validate_expecting_impl(&held, DATA, &wanted)
            .expect_err("the product held is not the product required");
        assert_eq!(refusal.dimension().as_deref(), Some("shapes-graph"));

        // A selector that is not a digest refuses with NO dimension: nothing was
        // opened, so naming one would blame the product for the host's argument.
        let mistyped = product_validate_expecting_impl(&held, DATA, "not-a-digest")
            .expect_err("a non-digest selector is refused");
        assert_eq!(mistyped.dimension(), None);

        // The gap this closes: unbound, the very same bytes validate.
        product_validate_impl(&held, DATA).expect("an unbound validation cannot ask which product");
    }

    #[test]
    fn a_product_required_to_be_itself_validates_identically() {
        let product = pack_product_impl(
            SHAPES,
            None,
            &[],
            &[],
            None,
            &mut purrdf_core::CanonicalizationControl::new(
                purrdf_core::SearchPolicy::Unlimited,
                None,
            ),
        )
        .expect("product packed");
        let own = rendered_selector(&product);

        let bound = product_validate_expecting_impl(&product, DATA, &own)
            .expect("a product required to be itself validates");
        let unbound = product_validate_impl(&product, DATA).expect("validated");
        assert_eq!(
            bound, unbound,
            "stating which product you meant changes the door, not the answer",
        );

        // The rendering is the accepted spelling, and case on the way in is not
        // significant — a selector that passed through a manifest or a CI variable
        // must not be turned away for a shape the mechanism does not care about.
        product_validate_expecting_impl(&product, DATA, &own.to_uppercase())
            .expect("an upper-case selector names the same product");
    }

    /// The rebuild path answers the same "is this the product the host meant?"
    /// question `product_validate_expecting_impl` does: a product whose binding
    /// is not the one required is refused on `shapes-graph` even though its
    /// stage id is one this guest knows and the unbound rebuild would otherwise
    /// happily re-derive it.
    #[test]
    fn a_rebuilt_product_that_is_not_the_expected_one_is_refused_across_the_boundary() {
        let held = pack_product_impl(
            SHAPES,
            None,
            &[],
            &[],
            None,
            &mut purrdf_core::CanonicalizationControl::new(
                purrdf_core::SearchPolicy::Unlimited,
                None,
            ),
        )
        .expect("product packed");
        let wanted = rendered_selector(
            &pack_product_impl(
                OTHER_SHAPES,
                None,
                &[],
                &[],
                None,
                &mut purrdf_core::CanonicalizationControl::new(
                    purrdf_core::SearchPolicy::Unlimited,
                    None,
                ),
            )
            .expect("packed"),
        );
        assert_ne!(wanted, rendered_selector(&held));

        let refusal = product_validate_rebuild_expecting_impl(&held, DATA, &wanted)
            .expect_err("the product held is not the product required");
        assert_eq!(refusal.dimension().as_deref(), Some("shapes-graph"));

        // A selector that is not a digest refuses with NO dimension: nothing was
        // opened, so naming one would blame the product for the host's argument.
        let mistyped = product_validate_rebuild_expecting_impl(&held, DATA, "not-a-digest")
            .expect_err("a non-digest selector is refused");
        assert_eq!(mistyped.dimension(), None);

        // The gap this closes: the unbound rebuild restores the very same bytes,
        // because nothing in them states which product was meant.
        product_validate_rebuild_impl(&held, DATA)
            .expect("an unbound rebuild cannot ask which product was wanted");
    }

    /// The neighbouring VALID case: a product required to be ITSELF still
    /// rebuilds across the boundary, and reaches the byte-identical report the
    /// unbound rebuild and the bound admission-based validation both reach.
    #[test]
    fn a_rebuilt_product_required_to_be_itself_validates_identically() {
        let product = pack_product_impl(
            SHAPES,
            None,
            &[],
            &[],
            None,
            &mut purrdf_core::CanonicalizationControl::new(
                purrdf_core::SearchPolicy::Unlimited,
                None,
            ),
        )
        .expect("product packed");
        let own = rendered_selector(&product);

        let bound_rebuild = product_validate_rebuild_expecting_impl(&product, DATA, &own)
            .expect("a product required to be itself rebuilds");
        let unbound_rebuild =
            product_validate_rebuild_impl(&product, DATA).expect("the unbound rebuild validates");
        assert_eq!(
            bound_rebuild, unbound_rebuild,
            "stating which product you meant changes the door, not the answer",
        );

        let bound_admit = product_validate_expecting_impl(&product, DATA, &own)
            .expect("a product required to be itself admits");
        assert_eq!(
            bound_rebuild, bound_admit,
            "choosing to re-derive rather than restore the memo must not change the answer",
        );

        // The rendering is the accepted spelling, and case on the way in is not
        // significant — a selector that passed through a manifest or a CI
        // variable must not be turned away for a shape the mechanism does not
        // care about.
        product_validate_rebuild_expecting_impl(&product, DATA, &own.to_uppercase())
            .expect("an upper-case selector names the same product");
    }

    /// The shapes-graph tools' fixture: the W3C SHACL 1.2 declaration of
    /// `sh:SPARQLExprExpression` verbatim, a `sh:sparqlExpr` node naming `ex:yes` through
    /// `sh:prefixes` (`ex:Tag`), a labelled `shnex:var` node, a rule tagging every
    /// `ex:Item` through the same expression, and a counter rule stepping `ex:n` to 5 —
    /// exactly four term-generating rounds.
    pub(crate) const TOOLS_SHAPES: &str = r#"
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix shnex: <http://www.w3.org/ns/shacl-node-expr#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
@prefix ex: <http://example.org/ns#> .

sh:SPARQLExprExpression a sh:NamedParameterExpressionFunction ;
  rdfs:label "SPARQL expr expression"@en ;
  rdfs:comment "The class of node expressions based on SPARQL expressions (sh:sparqlExpr)."@en ;
  rdfs:isDefinedBy sh: ;
  rdfs:subClassOf sh:NamedParameterExpression,
  sh:SPARQLExecutable ;
  sh:parameter sh:SPARQLExprExpression-prefixes,
  sh:SPARQLExprExpression-sparqlExpr .

sh:SPARQLExprExpression-prefixes a sh:Parameter ;
  rdfs:isDefinedBy sh: ;
  sh:description "The prefixes that shall be applied before parsing the SPARQL query that gets derived from the sh:sparqlExpr expression. The object should define those prefixes using sh:declare."@en ;
  sh:name "prefixes"@en ;
  sh:nodeKind sh:BlankNodeOrIRI ;
  sh:path sh:prefixes .

sh:SPARQLExprExpression-sparqlExpr a sh:Parameter ;
  rdfs:isDefinedBy sh: ;
  sh:datatype xsd:string ;
  sh:description "The SPARQL expression that is executed during evaluation of this node expression."@en ;
  sh:keyParameter true ;
  sh:name "SPARQL expr"@en ;
  sh:path sh:sparqlExpr .

ex:Prefixes sh:declare [ sh:prefix "ex" ; sh:namespace "http://example.org/ns#"^^xsd:anyURI ] .
ex:Tag sh:sparqlExpr "ex:yes" ; sh:prefixes ex:Prefixes .
_:suffix shnex:var "suffix" .

ex:Tagger a sh:NodeShape ;
  sh:targetClass ex:Item ;
  sh:rule [ a sh:TripleRule ; sh:subject sh:this ; sh:predicate ex:tagged ;
            sh:object [ sh:sparqlExpr "ex:yes" ; sh:prefixes ex:Prefixes ] ] .

ex:Counter a sh:NodeShape ;
  sh:targetSubjectsOf ex:n ;
  sh:rule [ a sh:SPARQLRule ; sh:construct """PREFIX ex: <http://example.org/ns#>
CONSTRUCT { $this ex:n ?m } WHERE { $this ex:n ?k . FILTER(?k < 5) BIND(?k + 1 AS ?m) }""" ] .
"#;

    /// One `ex:Item` whose counter starts at 1.
    pub(crate) const TOOLS_DATA: &str = "<http://example.org/ns#a> \
        <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.org/ns#Item> .\n\
        <http://example.org/ns#a> <http://example.org/ns#n> \
        \"1\"^^<http://www.w3.org/2001/XMLSchema#integer> .\n";

    /// The inference graph the fixture's rules produce, in canonical order.
    fn tools_inference() -> String {
        let mut out = String::new();
        for n in 2..=5 {
            out.push_str("<http://example.org/ns#a> <http://example.org/ns#n> \"");
            out.push_str(&n.to_string());
            out.push_str("\"^^<http://www.w3.org/2001/XMLSchema#integer> .\n");
        }
        out.push_str(
            "<http://example.org/ns#a> <http://example.org/ns#tagged> \
             <http://example.org/ns#yes> .\n",
        );
        out
    }

    /// Finite capacity settings reach the shared evaluator and refusal messages
    /// name the JavaScript host's controls. Native coverage owns large models.
    #[test]
    fn wasm_apply_rules_capacity_limits() {
        use std::fmt::Write as _;
        let mut data = String::new();
        for i in 0..3 {
            writeln!(
                data,
                "<http://example.org/ns#s{i}> <http://example.org/ns#p> \
                 <http://example.org/ns#o{i}> ."
            )
            .expect("write to String");
        }
        let copy =
            "PREFIX ex: <http://example.org/ns#>\nRULE { ?s ex:q ?o } WHERE { ?s ex:p ?o }\n";
        let request = purrdf_validate::RulesRequest {
            data_nt: &data,
            srl: Some(copy),
            max_stored_facts: Some(4),
            host: purrdf_validate::RulesHost::Wasm,
            ..purrdf_validate::RulesRequest::default()
        };
        let refused = apply_rules_impl(
            &request,
            None,
            purrdf_validate::query::CoordinateInputs::default(),
        )
        .expect_err("six facts exceed the selected ceiling")
        .to_string();
        assert!(
            refused.contains("5 facts observed, 4 permitted (the caller's limit)")
                && refused.ends_with("raise it with shaclApplyRules's maxStoredFacts"),
            "{refused}"
        );
        let raised = apply_rules_impl(
            &purrdf_validate::RulesRequest {
                max_stored_facts: Some(6),
                ..request
            },
            None,
            purrdf_validate::query::CoordinateInputs::default(),
        )
        .expect("a limit of exactly the store admits it");
        assert_eq!(raised.inferred_ntriples.lines().count(), 3);
        let steps = apply_rules_impl(
            &purrdf_validate::RulesRequest {
                max_stored_facts: None,
                max_join_steps: Some(1),
                ..request
            },
            None,
            purrdf_validate::query::CoordinateInputs::default(),
        )
        .expect_err("one join step")
        .to_string();
        assert!(
            steps.ends_with("raise it with shaclApplyRules's maxJoinSteps"),
            "{steps}"
        );
    }

    /// `shaclEntail`'s four rule-evaluation limits reach the engine and each refusal names
    /// THIS host's argument; the same run with the limits raised materializes the closure.
    #[test]
    fn wasm_entail_limits() {
        let run = |limits: purrdf_validate::RuleLimits| {
            entail_to_ntriples_impl(
                TOOLS_SHAPES,
                None,
                TOOLS_DATA,
                &[],
                &[],
                None,
                limits,
                None,
                purrdf_validate::query::CoordinateInputs::default(),
                &mut purrdf_core::CanonicalizationControl::new(
                    purrdf_core::SearchPolicy::Unlimited,
                    None,
                ),
            )
        };
        let cases = [
            (
                purrdf_validate::RuleLimits {
                    max_term_generating_rounds: Some(1),
                    ..purrdf_validate::RuleLimits::default()
                },
                "shaclEntail's maxTermGeneratingRounds",
            ),
            (
                purrdf_validate::RuleLimits {
                    max_generated_terms: Some(1),
                    ..purrdf_validate::RuleLimits::default()
                },
                "shaclEntail's maxGeneratedTerms",
            ),
            (
                purrdf_validate::RuleLimits {
                    max_stored_facts: Some(1),
                    ..purrdf_validate::RuleLimits::default()
                },
                "shaclEntail's maxStoredFacts",
            ),
            (
                purrdf_validate::RuleLimits {
                    max_join_steps: Some(1),
                    ..purrdf_validate::RuleLimits::default()
                },
                "shaclEntail's maxJoinSteps",
            ),
        ];
        for (limits, knob) in cases {
            let refused = run(limits).expect_err("a limit of one").to_string();
            assert!(refused.ends_with(knob), "{refused}");
        }
        let raised_owner = run(purrdf_validate::RuleLimits {
            max_term_generating_rounds: Some(64),
            max_generated_terms: Some(64),
            max_stored_facts: Some(64),
            max_join_steps: Some(4_096),
        })
        .expect("raised limits admit the counter")
        .ntriples;
        let raised = raised_owner.nquads();
        assert!(
            raised.contains(
                "<http://example.org/ns#a> <http://example.org/ns#n> \
                 \"5\"^^<http://www.w3.org/2001/XMLSchema#integer> ."
            ),
            "{raised}"
        );
    }

    /// A shapes graph whose `sh:SPARQLRule` infers `COALESCE($shapesGraph, ex:none)` and
    /// reads the shapes graph through `GRAPH $shapesGraph`.
    const SHAPES_GRAPH_RULES: &str = r#"@prefix ex: <http://example.org/ns#> .
@prefix sh: <http://www.w3.org/ns/shacl#> .
ex:S a sh:NodeShape ; sh:targetClass ex:Person ; ex:marker ex:secret ;
  sh:rule [ a sh:SPARQLRule ; sh:construct """
    CONSTRUCT { $this <http://example.org/ns#shapesGraph> ?g }
    WHERE { BIND (COALESCE($shapesGraph, <http://example.org/ns#none>) AS ?g) }""" ] ;
  sh:rule [ a sh:SPARQLRule ; sh:construct """
    CONSTRUCT { $this <http://example.org/ns#marked> ?m }
    WHERE { GRAPH $shapesGraph { $currentShape <http://example.org/ns#marker> ?m } }""" ] .
"#;

    /// `shaclApplyRules`' and `shaclEntail`'s `shapesGraph`: named, a SPARQL rule's
    /// `$shapesGraph` is the IRI and `GRAPH $shapesGraph` reads the shapes graph; omitted,
    /// it is an ordinary variable. Beside `srl` it throws, and the rule set alone runs.
    #[test]
    fn wasm_rules_shapes_graph() {
        let data = "<http://example.org/ns#alice> \
            <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.org/ns#Person> .\n";
        let named = "<http://example.org/ns#alice> <http://example.org/ns#shapesGraph> \
            <http://example.org/shapes-graph> .";
        let unnamed = "<http://example.org/ns#alice> <http://example.org/ns#shapesGraph> \
            <http://example.org/ns#none> .";
        let marked = "<http://example.org/ns#alice> <http://example.org/ns#marked> \
            <http://example.org/ns#secret> .";
        let request = purrdf_validate::RulesRequest {
            data_nt: data,
            shapes_ttl: Some(SHAPES_GRAPH_RULES),
            ..purrdf_validate::RulesRequest::default()
        };
        let with = apply_rules_impl(
            &purrdf_validate::RulesRequest {
                shapes_graph: Some("http://example.org/shapes-graph"),
                ..request
            },
            None,
            purrdf_validate::query::CoordinateInputs::default(),
        )
        .expect("rules run")
        .inferred_ntriples;
        assert!(with.contains(named) && with.contains(marked), "{with}");
        let without = apply_rules_impl(
            &request,
            None,
            purrdf_validate::query::CoordinateInputs::default(),
        )
        .expect("rules run")
        .inferred_ntriples;
        assert!(
            without.contains(unnamed) && !without.contains(marked),
            "{without}"
        );

        let entailed_owner = entail_to_ntriples_impl(
            SHAPES_GRAPH_RULES,
            None,
            data,
            &[],
            &[],
            Some("http://example.org/shapes-graph"),
            purrdf_validate::RuleLimits::default(),
            None,
            purrdf_validate::query::CoordinateInputs::default(),
            &mut purrdf_core::CanonicalizationControl::new(
                purrdf_core::SearchPolicy::Unlimited,
                None,
            ),
        )
        .expect("entails")
        .ntriples;
        let entailed = entailed_owner.nquads();
        assert!(
            entailed.contains(named) & entailed.contains(marked),
            "{entailed}"
        );
        let plain_owner = entail_to_ntriples_impl(
            SHAPES_GRAPH_RULES,
            None,
            data,
            &[],
            &[],
            None,
            purrdf_validate::RuleLimits::default(),
            None,
            purrdf_validate::query::CoordinateInputs::default(),
            &mut purrdf_core::CanonicalizationControl::new(
                purrdf_core::SearchPolicy::Unlimited,
                None,
            ),
        )
        .expect("entails")
        .ntriples;
        let plain = plain_owner.nquads();
        assert!(
            plain.contains(unnamed) && !plain.contains(marked),
            "{plain}"
        );

        let srl = purrdf_validate::RulesRequest {
            data_nt: data,
            srl: Some(
                "PREFIX ex: <http://example.org/ns#>\nRULE { ?x ex:tagged true } WHERE { ?x a ex:Person }\n",
            ),
            ..purrdf_validate::RulesRequest::default()
        };
        assert!(
            apply_rules_impl(
                &purrdf_validate::RulesRequest {
                    shapes_graph: Some("http://example.org/shapes-graph"),
                    ..srl
                },
                None,
                purrdf_validate::query::CoordinateInputs::default()
            )
            .is_err()
        );
        assert!(
            apply_rules_impl(
                &srl,
                None,
                purrdf_validate::query::CoordinateInputs::default()
            )
            .is_ok()
        );
    }

    /// The rules entry point: the inference graph alone, the proof on request, the
    /// round limit refusing at 3 and completing at 4, and SPARQL 1.2 RL text.
    #[test]
    fn wasm_apply_rules() {
        let request = purrdf_validate::RulesRequest {
            data_nt: TOOLS_DATA,
            shapes_ttl: Some(TOOLS_SHAPES),
            ..purrdf_validate::RulesRequest::default()
        };
        let plain = apply_rules_impl(
            &request,
            None,
            purrdf_validate::query::CoordinateInputs::default(),
        )
        .expect("rules run");
        assert_eq!(plain.inferred_ntriples, tools_inference());
        assert_eq!(plain.proof, None);
        let explained = apply_rules_impl(
            &purrdf_validate::RulesRequest {
                explain: true,
                ..request
            },
            None,
            purrdf_validate::query::CoordinateInputs::default(),
        )
        .expect("rules run");
        let proof = explained.proof.expect("a proof was asked for");
        assert_eq!(proof.matches("derived ").count(), 5, "{proof}");
        let refused = apply_rules_impl(
            &purrdf_validate::RulesRequest {
                max_term_generating_rounds: Some(3),
                ..request
            },
            None,
            purrdf_validate::query::CoordinateInputs::default(),
        )
        .expect_err("three rounds are too few")
        .to_string();
        assert!(refused.contains("past the limit of 3"), "{refused}");
        let enough = apply_rules_impl(
            &purrdf_validate::RulesRequest {
                max_term_generating_rounds: Some(4),
                ..request
            },
            None,
            purrdf_validate::query::CoordinateInputs::default(),
        )
        .expect("four rounds suffice");
        assert_eq!(enough.inferred_ntriples, tools_inference());
        let srl = apply_rules_impl(
            &purrdf_validate::RulesRequest {
                data_nt: TOOLS_DATA,
                srl: Some(
                    "PREFIX ex: <http://example.org/ns#>\n\
                 RULE { ?x ex:q ?y } WHERE { ?x ex:n ?y }\nDATA { ex:d ex:q 2 }\n",
                ),
                explain: true,
                ..purrdf_validate::RulesRequest::default()
            },
            None,
            purrdf_validate::query::CoordinateInputs::default(),
        )
        .expect("SPARQL 1.2 RL runs");
        assert_eq!(
            srl.inferred_ntriples,
            "<http://example.org/ns#a> <http://example.org/ns#q> \
             \"1\"^^<http://www.w3.org/2001/XMLSchema#integer> .\n\
             <http://example.org/ns#d> <http://example.org/ns#q> \
             \"2\"^^<http://www.w3.org/2001/XMLSchema#integer> .\n"
        );
        assert!(srl.proof.expect("proof").contains("  data-block\n"));
        assert!(
            apply_rules_impl(
                &purrdf_validate::RulesRequest {
                    data_nt: TOOLS_DATA,
                    ..purrdf_validate::RulesRequest::default()
                },
                None,
                purrdf_validate::query::CoordinateInputs::default()
            )
            .is_err(),
            "no rule source"
        );
    }

    /// A passed rule-evaluation limit names this host's own argument, and the
    /// generated-term budget is exact: the tools rule set adds six terms (the counter's
    /// four steps, `ex:tagged` and `ex:yes`), so a budget of 6 admits it and 5 does not.
    #[test]
    fn wasm_apply_rules_names_its_own_limit_arguments() {
        let request = purrdf_validate::RulesRequest {
            data_nt: TOOLS_DATA,
            shapes_ttl: Some(TOOLS_SHAPES),
            host: purrdf_validate::RulesHost::Wasm,
            ..purrdf_validate::RulesRequest::default()
        };
        let rounds = apply_rules_impl(
            &purrdf_validate::RulesRequest {
                max_term_generating_rounds: Some(3),
                ..request
            },
            None,
            purrdf_validate::query::CoordinateInputs::default(),
        )
        .expect_err("three rounds are too few")
        .to_string();
        assert!(
            rounds.ends_with("raise the limit with shaclApplyRules's maxTermGeneratingRounds"),
            "{rounds}"
        );
        let terms = apply_rules_impl(
            &purrdf_validate::RulesRequest {
                max_generated_terms: Some(5),
                ..request
            },
            None,
            purrdf_validate::query::CoordinateInputs::default(),
        )
        .expect_err("five terms are too few")
        .to_string();
        assert!(
            terms.contains("6 terms were inferred beyond the input's"),
            "{terms}"
        );
        assert!(
            terms.contains("past the budget of 5 (the caller's budget)"),
            "{terms}"
        );
        assert!(
            terms.ends_with("raise the budget with shaclApplyRules's maxGeneratedTerms"),
            "{terms}"
        );
        let enough = apply_rules_impl(
            &purrdf_validate::RulesRequest {
                max_generated_terms: Some(6),
                ..request
            },
            None,
            purrdf_validate::query::CoordinateInputs::default(),
        )
        .expect("six terms suffice");
        assert_eq!(enough.inferred_ntriples, tools_inference());
    }

    /// A SPARQL 1.2 RL rule set's `IMPORTS` resolve from the import table: the imported
    /// rule's inference appears, an unsupplied import and an unused entry are refused with
    /// the shared boundary's text.
    #[test]
    fn wasm_apply_rules_resolves_srl_imports() {
        const IMPORTING: &str = "PREFIX ex: <http://example.org/ns#>\n\
            IMPORTS <http://example.org/more>\nRULE { ?x ex:q ?y } WHERE { ?x ex:n ?y }\n";
        const IMPORTED: &str = "PREFIX ex: <http://example.org/ns#>\n\
            RULE { ?x ex:counted true } WHERE { ?x ex:q ?y }\n";
        const LONE: &str =
            "PREFIX ex: <http://example.org/ns#>\nRULE { ?x ex:q ?y } WHERE { ?x ex:n ?y }\n";
        const COUNTED: &str = "<http://example.org/ns#a> <http://example.org/ns#counted> \
            \"true\"^^<http://www.w3.org/2001/XMLSchema#boolean> .\n";
        let table = [("http://example.org/more", IMPORTED)];
        let run = |srl: &'static str, imports: &[(&str, &str)]| {
            apply_rules_impl(
                &purrdf_validate::RulesRequest {
                    data_nt: TOOLS_DATA,
                    srl: Some(srl),
                    imports,
                    ..purrdf_validate::RulesRequest::default()
                },
                None,
                purrdf_validate::query::CoordinateInputs::default(),
            )
            .map(|outcome| outcome.inferred_ntriples)
            .map_err(|error| error.to_string())
        };
        assert!(run(IMPORTING, &table).expect("resolves").contains(COUNTED));
        assert_eq!(
            run(IMPORTING, &[]).expect_err("unsupplied"),
            "SPARQL 1.2 RL import <http://example.org/more> failed: no import-table entry \
             supplies the rule set it names, and PurRDF fetches nothing it was not handed; \
             supply that rule set's text under this IRI"
        );
        assert_eq!(
            run(LONE, &table).expect_err("unused"),
            "the SPARQL 1.2 RL rule set's import closure never reaches \
             <http://example.org/more>, so the import table's rule set would be read and never \
             used; remove it"
        );
    }

    /// The node-expression entry point: a `sh:sparqlExpr` node natively with its
    /// prefixes, a labelled blank node reading a `NAME=TERM` scope binding, and the
    /// refusals beside them.
    #[test]
    fn wasm_eval_node_expr() {
        assert_eq!(
            eval_node_expr_impl(
                TOOLS_SHAPES,
                None,
                TOOLS_DATA,
                ExprInputs::node("http://example.org/ns#Tag"),
                "http://example.org/ns#a",
                &[],
                &[],
                &[],
                None
            )
            .map(|outcome| outcome.outputs)
            .map_err(|error| error.to_string()),
            Ok(vec!["<http://example.org/ns#yes>".to_owned()])
        );
        assert_eq!(
            eval_node_expr_impl(
                TOOLS_SHAPES,
                None,
                TOOLS_DATA,
                ExprInputs::node("_:suffix"),
                "http://example.org/ns#a",
                &["suffix=\"!\"@en".to_owned()],
                &[],
                &[],
                None
            )
            .map(|outcome| outcome.outputs)
            .map_err(|error| error.to_string()),
            Ok(vec!["\"!\"@en".to_owned()])
        );
        let unknown = eval_node_expr_impl(
            TOOLS_SHAPES,
            None,
            TOOLS_DATA,
            ExprInputs::node("_:nosuch"),
            "http://example.org/ns#a",
            &[],
            &[],
            &[],
            None,
        )
        .expect_err("an unknown label")
        .to_string();
        assert!(
            unknown.contains("mentions no blank node _:nosuch"),
            "{unknown}"
        );
        let no_equals = eval_node_expr_impl(
            TOOLS_SHAPES,
            None,
            TOOLS_DATA,
            ExprInputs::node("_:suffix"),
            "http://example.org/ns#a",
            &["suffix".to_owned()],
            &[],
            &[],
            None,
        )
        .expect_err("a binding with no `=`")
        .to_string();
        assert!(no_equals.contains("not NAME=TERM"), "{no_equals}");
    }

    /// A node-expression evaluation reports the shapes graph's mandatory diagnostic — a
    /// shape with an empty `sh:in` list — as a structured `{ rule, shape }`, and none for the
    /// neighbour whose list has a member; the output is the expression's either way.
    #[test]
    fn wasm_eval_node_expr_reports_the_mandatory_diagnostic() {
        let shapes = |members: &str| {
            format!(
                "@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
                 @prefix ex: <http://example.org/ns#> .\n\
                 ex:Listed a sh:NodeShape ; sh:in ( {members} ) .\n"
            )
        };
        let eval = |shapes: &str| {
            eval_node_expr_impl(
                shapes,
                None,
                TOOLS_DATA,
                ExprInputs::node("http://example.org/ns#Constant"),
                "http://example.org/ns#a",
                &[],
                &[],
                &[],
                None,
            )
            .expect("evaluates")
        };
        let empty = eval(&shapes(""));
        assert_eq!(empty.outputs, ["<http://example.org/ns#Constant>"]);
        let values = diagnostic_values(&empty.diagnostics);
        assert_eq!(values.len(), 1);
        assert_eq!(values[0].rule(), "in-minListLength");
        assert_eq!(values[0].shape(), "<http://example.org/ns#Listed>");
        let member = eval(&shapes("ex:one"));
        assert_eq!(member.outputs, ["<http://example.org/ns#Constant>"]);
        assert_eq!(diagnostic_values(&member.diagnostics).len(), 0);
    }

    /// An anonymous expression named by a walk and inline as Turtle, each refusal beside
    /// a valid neighbour: a step reaching two values beside one reaching one, two roots
    /// beside one, and two selectors beside one.
    #[test]
    fn wasm_eval_node_expr_selectors() {
        use purrdf_core::vocab::sh::NS as SH;
        let eval = |expr: ExprInputs<'_>| {
            eval_node_expr_impl(
                TOOLS_SHAPES,
                None,
                TOOLS_DATA,
                expr,
                "http://example.org/ns#a",
                &[],
                &[],
                &[],
                None,
            )
            .map(|outcome| outcome.outputs)
            .map_err(|error| error.to_string())
        };
        let yes = Ok(vec!["<http://example.org/ns#yes>".to_owned()]);
        let tagger_walk = [format!("{SH}rule"), format!("{SH}object")];
        assert_eq!(
            eval(ExprInputs {
                at: Some("http://example.org/ns#Tagger"),
                via: &tagger_walk,
                ..ExprInputs::default()
            }),
            yes
        );
        let one = ["http://www.w3.org/2000/01/rdf-schema#isDefinedBy".to_owned()];
        let parameter = format!("{SH}SPARQLExprExpression");
        assert_eq!(
            eval(ExprInputs {
                at: Some(&parameter),
                via: &one,
                ..ExprInputs::default()
            }),
            Ok(vec![format!("<{SH}>")])
        );
        let two = [format!("{SH}parameter")];
        let refused = eval(ExprInputs {
            at: Some(&parameter),
            via: &two,
            ..ExprInputs::default()
        })
        .expect_err("two values");
        assert!(refused.contains("reaches 2 values"), "{refused}");

        assert_eq!(
            eval(ExprInputs {
                turtle: Some("[ sh:sparqlExpr \"ex:yes\" ; sh:prefixes ex:Prefixes ] ."),
                ..ExprInputs::default()
            }),
            yes
        );
        let roots = eval(ExprInputs {
            turtle: Some("[ shnex:var \"a\" ] . [ shnex:var \"b\" ] ."),
            ..ExprInputs::default()
        })
        .expect_err("two roots");
        assert!(roots.contains("has 2 root blank nodes"), "{roots}");
        let both = eval(ExprInputs {
            expr: Some("http://example.org/ns#Tag"),
            turtle: Some("[ shnex:var \"a\" ] ."),
            ..ExprInputs::default()
        })
        .expect_err("two selectors");
        assert!(both.contains("2 of the expression node"), "{both}");
    }

    /// The lint entry point: the fixture certifies clean with `sh:sparqlExpr`'s function
    /// bound natively; a malformed neighbour carries findings.
    #[test]
    fn wasm_lint_shapes() {
        let clean = ShaclLintReport {
            report: lint_shapes_impl(TOOLS_SHAPES, None, &[], &[], None).expect("lint runs"),
        };
        assert!(clean.clean());
        assert_eq!(clean.findings(), 0);
        assert_eq!(clean.load_error(), None);
        assert!(
            clean.report().contains(
                "call native <http://www.w3.org/ns/shacl#SPARQLExprExpression> in sh:rule on \
                 <http://example.org/ns#Tagger>\n"
            ),
            "{}",
            clean.report()
        );
        let malformed = ShaclLintReport {
            report: lint_shapes_impl(
                &format!(
                    "{TOOLS_SHAPES}ex:Bad a sh:NodeShape ; \
                     sh:property [ sh:path ex:p ; sh:minCount \"one\" ] .\n"
                ),
                None,
                &[],
                &[],
                None,
            )
            .expect("lint runs"),
        };
        assert!(!malformed.clean());
        assert!(malformed.findings() >= 2, "{}", malformed.report());
        assert!(malformed.load_error().is_some());
        assert!(malformed.report().ends_with("clean false\n"));
        assert!(lint_shapes_impl("@@@ not turtle", None, &[], &[], None).is_err());

        // An empty sh:in list is a mandatory diagnostic, named by rule id; the clean
        // fixture above is its neighbour and carries none.
        assert!(
            clean.report().contains("diagnostics 0\n"),
            "{}",
            clean.report()
        );
        let empty_in = ShaclLintReport {
            report: lint_shapes_impl(
                &format!("{TOOLS_SHAPES}ex:Empty a sh:NodeShape ; sh:in () .\n"),
                None,
                &[],
                &[],
                None,
            )
            .expect("lint runs"),
        };
        assert!(!empty_in.clean());
        assert_eq!(empty_in.findings(), 1, "{}", empty_in.report());
        assert_eq!(empty_in.load_error(), None);
        assert!(
            empty_in.report().contains(
                "diagnostics 1\ndiagnostic in-minListLength <http://example.org/ns#Empty>\n"
            ),
            "{}",
            empty_in.report()
        );
    }

    /// `shaclCheckRules`' native core: every level answers its own question, a check
    /// refuses by stage, the import table resolves `IMPORTS`, and an unknown level is
    /// refused rather than read as the default.
    #[test]
    fn check_rules_answers_each_level() {
        let cyclic = "PREFIX ex: <http://example.org/ns#>\n\
            RULE { ?x ex:p ex:z } WHERE { ?x ex:q ex:o NOT { ?x ex:p ex:z } }\n";
        let acyclic = "PREFIX ex: <http://example.org/ns#>\n\
            RULE { ex:x ex:p ?n } WHERE GROUND { GROUP { ?s ex:p ?o } [ ?n := COUNT(*) ] }\n";
        for level in ["syntax", "well-formed"] {
            let checked = check_rules_impl(cyclic, None, &[], &[], Some(level)).expect(level);
            assert_eq!(checked.level().name(), level);
            assert!(checked.strata().is_none());
        }
        let refused = check_rules_impl(cyclic, None, &[], &[], None).expect_err("cyclic");
        assert!(
            matches!(&refused, ShapesError::Srl(cause) if matches!(cause.as_ref(), purrdf_shapes::srl::SrlError::Stratification { .. })),
            "{refused}"
        );
        let checked = check_rules_impl(acyclic, None, &[], &[], None).expect("acyclic");
        assert_eq!(checked.strata().map(<[_]>::len), Some(1));

        let importing = "PREFIX ex: <http://example.org/ns#>\nIMPORTS <http://example.org/more>\n\
            RULE { ?x ex:q ?y } WHERE { ?x ex:n ?y }\n";
        let imported = "PREFIX ex: <http://example.org/ns#>\nRULE { ?x ex:counted true } WHERE { ?x ex:q ?y }\n";
        assert!(check_rules_impl(importing, None, &[], &[], None).is_err());
        let resolved = check_rules_impl(
            importing,
            None,
            &["http://example.org/more".to_owned()],
            &[imported.to_owned()],
            None,
        )
        .expect("resolved");
        assert_eq!(resolved.imported(), ["http://example.org/more".to_owned()]);
        assert_eq!(resolved.document().rules().len(), 2);

        let unknown =
            check_rules_impl(acyclic, None, &[], &[], Some("stratify")).expect_err("no such level");
        assert!(
            unknown
                .to_string()
                .contains("is not a SPARQL 1.2 RL check level")
        );
    }

    /// W3C SHACL 1.0 `sparql/pre-binding/shapesGraph-001` through the exported
    /// `shaclValidateToSarif`, `shaclValidateChangesToSarif`, `shaclPackProduct` and
    /// `shaclLintShapes` cores: with `shapesGraph` named, the approved ONE result; without
    /// it, SHACL 1.2's ordinary unbound variable and a conforming data graph. A relative
    /// IRI with no base is refused beside its absolute neighbour.
    #[test]
    fn shapes_graph_001_honours_the_shapes_graph_iri() {
        let path = std::path::PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../vectors/shacl/sparql/pre-binding/shapesGraph-001.ttl"
        ))
        .canonicalize()
        .expect("the vendored W3C test file");
        let base = format!("file://{}", path.display());
        let shapes = std::fs::read_to_string(&path).expect("reads");
        // The test's data graph is the same file: its triples, as N-Triples.
        let dataset =
            purrdf::parse_dataset(shapes.as_bytes(), "text/turtle", Some(&base)).expect("parses");
        let data = String::from_utf8(
            purrdf::serialize_dataset(
                &*dataset,
                "application/n-quads",
                purrdf::SerializeGraph::Dataset,
            )
            .expect("serializes"),
        )
        .expect("N-Quads is UTF-8");
        let results = |sarif: &str| -> usize {
            let log: json::Value = json::read(sarif).expect("json");
            log["runs"][0]["results"]
                .as_array()
                .expect("a completed run always carries results")
                .len()
        };
        for (graph, expected) in [(Some(base.as_str()), 1usize), (None, 0)] {
            let sarif = validate_to_sarif_impl(&shapes, Some(&base), &data, None, &[], &[], graph)
                .expect("validates");
            assert_eq!(results(&sarif), expected, "validate, {graph:?}");
            let (sarif, _) = validate_changes_to_sarif_impl(
                &shapes,
                Some(&base),
                "",
                Some(&data),
                None,
                &[],
                &[],
                graph,
                None,
                None,
            )
            .expect("the change validates");
            assert_eq!(results(&sarif), expected, "change path, {graph:?}");
            let product = pack_product_impl(
                &shapes,
                Some(&base),
                &[],
                &[],
                graph,
                &mut purrdf_core::CanonicalizationControl::new(
                    purrdf_core::SearchPolicy::Unlimited,
                    None,
                ),
            )
            .expect("packs");
            let sarif = purrdf_validate::validate_with_shapes_product(
                &product,
                &data,
                &purrdf_validate::SarifOptions::default(),
            )
            .expect("the product validates");
            assert_eq!(results(&sarif), expected, "product, {graph:?}");
            assert!(lint_shapes_impl(&shapes, Some(&base), &[], &[], graph).is_ok());
        }
        let relative = validate_to_sarif_impl(
            &shapes,
            None,
            &data,
            None,
            &[],
            &[],
            Some("shapesGraph-001.ttl"),
        )
        .expect_err("no base: the relative IRI names no graph");
        assert!(
            relative
                .to_string()
                .starts_with("shapes graph `shapesGraph-001.ttl`: iri-relative-no-base"),
            "{relative}"
        );
        let resolved = validate_to_sarif_impl(
            &shapes,
            Some(&base),
            &data,
            None,
            &[],
            &[],
            Some("shapesGraph-001.ttl"),
        )
        .expect("resolves against the base");
        assert_eq!(results(&resolved), 1);
    }
}
