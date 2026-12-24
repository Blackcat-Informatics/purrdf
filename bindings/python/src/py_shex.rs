// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! PyO3 Python bindings for `purrdf-shex` — the ShEx 2.1 schema layer and
//! fixed-shape-map validator, exposed as the `purrdf_native.shex` submodule
//! (mirroring [`crate::shacl`]).
//!
//! # Surface
//!
//! * [`validate`] — parse a schema (ShExC or ShExJ) and an RDF document
//!   (Turtle / N-Triples / N-Quads via the native `purrdf-rdf` codecs), run
//!   fixed-shape-map validation over the `(node, shape)` associations, and
//!   return one result dict per association.
//! * [`parse`] — parse a schema and return its canonical ShExJ (via
//!   [`purrdf_shex::ExactSchema::to_shexj`], every numeric facet bound written
//!   exactly) for schema tooling.
//!
//! ```python
//! from purrdf_native import shex
//!
//! schema = "PREFIX ex: <https://ex.example/> ex:S { ex:p . }"
//! data = "<https://ex.example/n> <https://ex.example/p> 1 ."
//! results = shex.validate(schema, data, [("https://ex.example/n", "https://ex.example/S")])
//! assert results[0]["conformant"]
//!
//! shexj = shex.parse(schema)  # canonical ShExJ JSON text
//! ```
//!
//! # Pattern law
//!
//! [`validate`]'s `xpath_regex` keyword selects a dated native XPath law for pattern
//! facets through [`purrdf_shex::validate_with_xpath`]; `None` keeps the compatibility
//! pattern behaviour.
//!
//! # Hard-fail
//!
//! Every typed engine error ([`purrdf_shex::ShexError`], a codec
//! `RdfDiagnostic`, a malformed node string) is a Python `ValueError` carrying
//! the engine's message; the pure-Rust cores below are panic-free so nothing
//! unwinds across the FFI boundary.

use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList};

use purrdf_shex::{ConformanceStatus, ExactSchema, ShapeSelector};

use crate::{DatasetView, GraphMatch, NativeRdfFormat, TermValue, parse_dataset};

/// The shape-map spelling that selects the schema's `start` shape expression.
const START_SELECTOR: &str = "START";

use crate::py_store::presentation::{native_value_error, with_native_error};

/// Parse `schema` under `format` (`"shexc"` or `"shexj"`); `base` resolves the
/// relative IRIs of EITHER syntax — ShExJ is a JSON-LD dialect whose IRI-valued
/// members are document-relative just as ShExC's IRIREFs are.
/// The schema, with every numeric facet bound kept exactly as written
/// ([`ExactSchema`]), so a facet compares against its own digits, never a double.
fn parse_schema(schema: &str, format: &str, base: Option<&str>) -> PyResult<ExactSchema> {
    match format {
        "shexc" => ExactSchema::parse_shexc(schema, base).map_err(|cause| {
            Python::attach(|py| {
                with_native_error(py, PyValueError::new_err(cause.to_string()), Some(&cause))
            })
        }),
        "shexj" => ExactSchema::parse_shexj(schema, base).map_err(|cause| {
            Python::attach(|py| {
                with_native_error(py, PyValueError::new_err(cause.to_string()), Some(&cause))
            })
        }),
        other => Err(PyValueError::new_err(format!(
            "unknown schema format `{other}` (expected \"shexc\" or \"shexj\")"
        ))),
    }
}

/// Map the Python-surface data format name (`turtle`, `ntriples`, `nquads`) onto
/// the native codec's media type, refusing any other name. The one mapping every
/// binding that accepts a data-graph `format` string uses.
pub(crate) fn data_media_type(format: &str) -> Result<&'static str, String> {
    match format {
        "turtle" => Ok(NativeRdfFormat::Turtle.media_type()),
        "ntriples" => Ok(NativeRdfFormat::NTriples.media_type()),
        "nquads" => Ok(NativeRdfFormat::NQuads.media_type()),
        other => Err(format!(
            "unknown data format `{other}` (expected \"turtle\", \"ntriples\", or \"nquads\")"
        )),
    }
}

/// Decode a shape-map focus-node string into a [`TermValue`]:
///
/// * `_:label` — a blank node;
/// * `<iri>` or a bare IRI — an IRI;
/// * `"…"`, `"…"@lang`, `"…"^^<dt>`, and the other Turtle literal spellings —
///   a literal (parsed through the native Turtle codec, so escapes and
///   datatypes behave exactly as in data).
fn node_to_term_value(node: &str) -> PyResult<TermValue> {
    if let Some(label) = node.strip_prefix("_:") {
        return Ok(TermValue::blank(label));
    }
    if let Some(inner) = node.strip_prefix('<').and_then(|s| s.strip_suffix('>')) {
        return Ok(TermValue::iri(inner));
    }
    if node.starts_with('"') || node.starts_with('\'') {
        return literal_term_value(node);
    }
    Ok(TermValue::iri(node))
}

/// Parse a Turtle literal token into its [`TermValue`] by embedding it as the
/// object of a one-triple document (the native codec owns escape/datatype
/// semantics, so this stays byte-faithful to data parsing).
fn literal_term_value(node: &str) -> PyResult<TermValue> {
    let doc = format!("<urn:x-purrdf:s> <urn:x-purrdf:p> {node} .\n");
    let dataset = parse_dataset(doc.as_bytes(), NativeRdfFormat::Turtle.media_type(), None)
        .map_err(|e| native_value_error(format!("invalid literal node `{node}`: {e}"), &e))?;
    let mut quads = dataset.quads_for_pattern(None, None, None, GraphMatch::Any);
    let (Some(quad), None) = (quads.next(), quads.next()) else {
        return Err(PyValueError::new_err(format!(
            "invalid literal node `{node}`"
        )));
    };
    dataset.term_value(quad.o).map_err(|e| {
        Python::attach(|py| {
            with_native_error(
                py,
                PyValueError::new_err(format!("invalid literal node `{node}`: {e}")),
                Some(&e),
            )
        })
    })
}

/// Decode a shape-map shape string: the literal `"START"` selects the schema's
/// start shape; anything else is a shape label (IRI or `_:`-prefixed blank).
fn shape_selector(shape: &str) -> ShapeSelector {
    if shape == START_SELECTOR {
        ShapeSelector::Start
    } else {
        ShapeSelector::Label(shape.to_owned())
    }
}

// ── the PyO3 surface ─────────────────────────────────────────────────────────────

/// Validate a fixed shape map against an RDF document.
///
/// `map` is a list of `(node, shape)` associations: `node` is an IRI (bare or
/// `<…>`-wrapped), a `_:`-prefixed blank node, or a Turtle literal token;
/// `shape` is a shape label, or the literal string `"START"` for the schema's
/// start shape. Returns one dict per association, in input order, with keys
/// `"node"` / `"shape"` (echoed verbatim), `"conformant"` (bool), and
/// `"reason"` (`None`, or the deepest failure for a nonconformant entry).
///
/// `xpath_regex` selects the dated native XPath law a `/pattern/flags` facet is
/// matched under, by its stable name: `"xpath-2.0-2010-12-14"` (XPath F&O 2.0 Second
/// Edition) or `"xpath-3.1-2017-03-21"` (XPath F&O 3.1), the root module's
/// `XPATH_REGEX_PROFILES`, matched exactly; any other value raises `ValueError` naming
/// the accepted ones. `None` (the default) keeps the compatibility pattern behaviour
/// unchanged. Under a selected law a pattern or flag the law refuses makes its entry
/// nonconformant, as any failed facet does; a native resource refusal (an `xpath-*`
/// code, under finite production bounds) raises `ValueError` for the whole map rather
/// than reporting any entry.
///
/// `matcher_maximum_states` admits assignment-prefix states per ambiguous
/// neighbourhood (default 200,000), including terminal cardinality checks. Zero
/// refuses its first state. Exhaustion raises `ValueError` with message identity
/// `shex-matcher-work` and exact unsigned `attempted`/`maximum` parameters;
/// no partial report is returned.
#[pyfunction]
#[pyo3(signature = (schema, data, map, *, schema_format="shexc", data_format="turtle", base=None, xpath_regex=None, matcher_maximum_states=200_000))]
#[allow(
    clippy::needless_pass_by_value,
    reason = "the binding ABI receives owned values"
)]
#[allow(
    clippy::too_many_arguments,
    reason = "each validation-request option is named explicitly at the call site"
)]
fn validate(
    py: Python<'_>,
    schema: &str,
    data: &str,
    map: Vec<(String, String)>,
    schema_format: &str,
    data_format: &str,
    base: Option<&str>,
    xpath_regex: Option<&str>,
    matcher_maximum_states: u64,
) -> PyResult<Py<PyAny>> {
    let selection = crate::xpath_regex::selection(xpath_regex)?;
    // Schema parse, data parse, and validation run detached (GIL released);
    // the per-association result dicts are built after the GIL is reacquired.
    let map_ref = &map;
    let result = py.detach(|| {
        let schema = parse_schema(schema, schema_format, base)?;
        let media_type = data_media_type(data_format).map_err(PyValueError::new_err)?;
        let dataset = parse_dataset(data.as_bytes(), media_type, base)
            .map_err(|e| native_value_error(e.to_string(), &e))?;

        let mut associations = Vec::with_capacity(map_ref.len());
        for (node, shape) in map_ref {
            associations.push((node_to_term_value(node)?, shape_selector(shape)));
        }
        let options = purrdf_shex::ValidationOptions::default()
            .with_matcher_limits(purrdf_shex::MatcherLimits::new(matcher_maximum_states));
        match selection {
            None => purrdf_shex::validate_exact(&schema, &dataset, &associations, &options),
            Some((profile, limits)) => purrdf_shex::validate_exact_with_xpath(
                &schema,
                &dataset,
                &associations,
                &options,
                profile,
                limits,
            ),
        }
        .map_err(|error| validation_error(&error))
    })?;

    let out = PyList::empty(py);
    for ((node, shape), entry) in map.iter().zip(&result.entries) {
        let d = PyDict::new(py);
        d.set_item("node", node)?;
        d.set_item("shape", shape)?;
        d.set_item("conformant", entry.status == ConformanceStatus::Conformant)?;
        d.set_item("reason", entry.reason.clone())?;
        out.append(d)?;
    }
    Ok(out.into_any().unbind())
}

/// Preserve matcher counters and native XPath refusal identity at the Python boundary.
fn validation_error(error: &purrdf_shex::ValidationError) -> PyErr {
    let refused = match error {
        purrdf_shex::ValidationError::Regex(cause) => {
            match purrdf_validate::xpath_regex::refusal_code(cause) {
                Some(code) => {
                    crate::py_store::presentation::refusal_value_error(cause.to_string(), code)
                }
                None => PyValueError::new_err(cause.to_string()),
            }
        }
        purrdf_shex::ValidationError::MatcherWork { attempted, maximum } => {
            let error = crate::py_store::presentation::refusal_value_error(
                error.to_string(),
                "shex-matcher-work",
            );
            Python::attach(|py| {
                let attached = (|| -> PyResult<()> {
                    let record = error.value(py).getattr("presentation")?;
                    let parameters = record.get_item("parameters")?;
                    for (name, number) in
                        [("attempted", *attempted), ("maximum", u128::from(*maximum))]
                    {
                        let typed = PyDict::new(py);
                        typed.set_item("kind", "unsigned")?;
                        typed.set_item("value", number)?;
                        parameters.set_item(name, typed)?;
                    }
                    Ok(())
                })();
                attached.map_or_else(|failure| failure, |()| error)
            })
        }
        other => PyValueError::new_err(other.to_string()),
    };
    Python::attach(|py| with_native_error(py, refused, Some(error)))
}

/// Parse a ShEx schema (`format` is `"shexc"` or `"shexj"`) and return its
/// canonical ShExJ JSON text (via [`purrdf_shex::ExactSchema::to_shexj`], each
/// numeric facet bound written exactly as kept), for schema tooling and
/// cross-syntax round-trips.
#[pyfunction]
#[pyo3(signature = (schema, *, format="shexc", base=None))]
fn parse(py: Python<'_>, schema: &str, format: &str, base: Option<&str>) -> PyResult<String> {
    // Parse + canonical ShExJ emission run detached (GIL released).
    py.detach(|| {
        let schema = parse_schema(schema, format, base)?;
        Ok(schema.to_shexj())
    })
}

/// Register the `purrdf-shex` surface on a Python module. Called by the
/// unified `purrdf_native` cdylib to populate the `purrdf_native.shex`
/// submodule (mirroring [`crate::shacl::register`]).
pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(validate, m)?)?;
    m.add_function(wrap_pyfunction!(parse, m)?)?;
    Ok(())
}
