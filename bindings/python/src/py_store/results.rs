// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! SPARQL **Results** serialization / parsing for the `purrdf` Python extension: the
//! four W3C SPARQL Results codecs.
//!
//! The native SPARQL surface materializes a SELECT/ASK/CONSTRUCT result into the
//! [`PyQuerySolutions`](super::query::PyQuerySolutions) family, but there was no
//! way to emit a SELECT/ASK result in the four W3C SPARQL **Results** formats
//! (JSON / XML / CSV / TSV) or to read one back. This module bridges the compat
//! `Result` object model to [`purrdf_sparql_results`](crate::sparql); the shim's
//! `Result.serialize(format=...)` / `Result.parse(...)` call these codecs.
//!
//! Every emitter is byte-deterministic by construction (the crate's hand-rolled
//! writers), so goldens are stable. Reads support JSON and XML (the two formats
//! the native crate can parse); CSV/TSV reads stay deferred on the Python side.

use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PyList, PyTuple};

use super::presentation::{prefixed_refusal, with_native_error};
use super::query::term_value_to_rdf;
use super::term::{extract_term, rdf_term_to_value, term_to_py};
use crate::sparql::{
    ParsedSolutions, ProvenanceNamespace, ResultProvenance, SparqlResultsFormat, from_json,
    from_json_boolean, from_xml, from_xml_boolean, provenance_from_json, provenance_from_xml,
    serialize as serialize_results,
};
use crate::{RdfDatasetBuilder, SparqlResult, TermValue};

/// The results format `name` names, read by [`SparqlResultsFormat::from_name`]: the
/// short token (`json`/`xml`/`csv`/`tsv`), the media type or an alias, in any ASCII
/// case.
fn parse_format(name: &str) -> PyResult<SparqlResultsFormat> {
    SparqlResultsFormat::require_name(name)
        .map_err(|cause| Python::attach(|py| super::presentation::native_refusal(py, &cause)))
}

/// Decode `provenance_namespace` (nullable `(prefix, iri)`) into an optional
/// [`ProvenanceNamespace`] anchoring the additive `purrdf` provenance extension.
/// `None` (the default) emits pure-W3C output, exactly as before this parameter
/// existed. When supplied, `query_hash` fills the query-identity slot: this Python
/// surface serializes an already-materialized `Result` object (RDFLib parity), which
/// carries no query text of its own to hash, so a caller supplies whatever opaque
/// query identity they hold.
fn decode_provenance(
    namespace: Option<(String, String)>,
    query_hash: Option<String>,
) -> PyResult<(ResultProvenance, Option<ProvenanceNamespace>)> {
    let Some((prefix, iri)) = namespace else {
        return Ok((ResultProvenance::default(), None));
    };
    let namespace = ProvenanceNamespace::new(prefix, iri)
        .map_err(|e| prefixed_refusal("provenance_namespace", &e))?;
    let provenance = ResultProvenance {
        query_hash,
        engine: Some(purrdf_validate::query::ENGINE_LABEL.to_owned()),
        solutions: Vec::new(),
    };
    Ok((provenance, Some(namespace)))
}

/// Serialize a SELECT result (variables + dense rows of native terms) to the
/// requested SPARQL Results `format`.
///
/// Each cell is either `None` (unbound) or a native term object
/// (`NamedNode`/`BlankNode`/`Literal`/`Triple`). Returns the encoded document
/// bytes; the emitter is byte-deterministic. `format` accepts json/srj/sparql-json,
/// xml/sparql-xml, csv/tsv and their media types, ignoring ASCII case and surrounding
/// whitespace.
///
/// `provenance_namespace` (nullable `(prefix, iri)`) anchors the additive `purrdf`
/// provenance extension on a JSON/XML `format` under that namespace; `query_hash`
/// (nullable) supplies the caller's own opaque query identity for it. `None` for
/// either leaves pure-W3C output / an unpopulated field, exactly as before these
/// parameters existed. Read the extension back with
/// [`provenance_from_json_py`]/[`provenance_from_xml_py`] under the SAME namespace.
#[pyfunction]
#[pyo3(signature = (format, variables, rows, *, provenance_namespace=None, query_hash=None))]
pub(crate) fn serialize_sparql_solutions<'py>(
    py: Python<'py>,
    format: &str,
    variables: Vec<String>,
    rows: Vec<Vec<Option<Py<PyAny>>>>,
    provenance_namespace: Option<(String, String)>,
    query_hash: Option<String>,
) -> PyResult<Bound<'py, PyBytes>> {
    let fmt = parse_format(format)?;
    let mut native_rows: Vec<Vec<Option<TermValue>>> = Vec::with_capacity(rows.len());
    for row in rows {
        let mut cells: Vec<Option<TermValue>> = Vec::with_capacity(row.len());
        for cell in row {
            match cell {
                None => cells.push(None),
                Some(obj) => {
                    let term = extract_term(obj.bind(py))?;
                    cells.push(Some(rdf_term_to_value(&term)));
                }
            }
        }
        native_rows.push(cells);
    }
    let aux = RdfDatasetBuilder::new()
        .freeze()
        .map_err(|e| super::presentation::native_refusal(py, &e))?;
    let result = SparqlResult::Solutions {
        variables,
        rows: native_rows,
        aux: aux.into(),
    };
    let (prov, namespace) = decode_provenance(provenance_namespace, query_hash)?;
    // The native serialization runs detached (GIL released).
    #[expect(
        clippy::result_large_err,
        reason = "The shared results error retains original cleanup owners inline without allocating after refusal; the detached call preserves it until Python error conversion."
    )]
    let outcome = py
        .detach(|| serialize_results(&result, fmt, &prov, namespace.as_ref()))
        .map_err(|e| prefixed_refusal("SPARQL results serialize error", &e))?;
    Ok(PyBytes::new(py, &outcome.bytes))
}

/// Serialize an ASK result (a boolean) to the requested SPARQL Results `format`.
///
/// Only JSON and XML carry a boolean; CSV/TSV reject it (the crate enforces the
/// support matrix), surfacing a `ValueError`. Format aliases, media types, ASCII
/// case and surrounding whitespace follow `serialize_sparql_solutions`.
///
/// `provenance_namespace`/`query_hash` behave exactly as on
/// [`serialize_sparql_solutions`].
#[pyfunction]
#[pyo3(signature = (format, value, *, provenance_namespace=None, query_hash=None))]
pub(crate) fn serialize_sparql_boolean<'py>(
    py: Python<'py>,
    format: &str,
    value: bool,
    provenance_namespace: Option<(String, String)>,
    query_hash: Option<String>,
) -> PyResult<Bound<'py, PyBytes>> {
    let fmt = parse_format(format)?;
    let result = SparqlResult::Boolean(value);
    let (prov, namespace) = decode_provenance(provenance_namespace, query_hash)?;
    #[expect(
        clippy::result_large_err,
        reason = "The shared results error retains original cleanup owners inline without allocating after refusal; the detached call preserves it until Python error conversion."
    )]
    let outcome = py
        .detach(|| serialize_results(&result, fmt, &prov, namespace.as_ref()))
        .map_err(|e| prefixed_refusal("SPARQL results serialize error", &e))?;
    Ok(PyBytes::new(py, &outcome.bytes))
}

/// Decode the additive `purrdf` provenance extension a SPARQL-results JSON document
/// carries under the namespace `prefix`/`iri` — the inverse of
/// [`serialize_sparql_solutions`]'s/[`serialize_sparql_boolean`]'s `provenance_namespace`.
/// Returns a `{"query_hash": str | None, "engine": str | None}` dict; a document with
/// no member under `prefix` (never written, or written under a different namespace)
/// decodes to both fields `None` rather than erroring.
#[pyfunction(name = "provenance_from_json")]
#[pyo3(signature = (data, prefix, iri))]
pub(crate) fn provenance_from_json_py<'py>(
    py: Python<'py>,
    data: &[u8],
    prefix: &str,
    iri: &str,
) -> PyResult<Bound<'py, PyDict>> {
    let namespace = ProvenanceNamespace::new(prefix, iri)
        .map_err(|e| prefixed_refusal("invalid provenance namespace", &e))?;
    let provenance = provenance_from_json(data, &namespace)
        .map_err(|e| prefixed_refusal("provenance decode error", &e))?;
    provenance_to_py_dict(py, &provenance)
}

/// The XML twin of [`provenance_from_json_py`].
#[pyfunction(name = "provenance_from_xml")]
#[pyo3(signature = (data, prefix, iri))]
pub(crate) fn provenance_from_xml_py<'py>(
    py: Python<'py>,
    data: &[u8],
    prefix: &str,
    iri: &str,
) -> PyResult<Bound<'py, PyDict>> {
    let namespace = ProvenanceNamespace::new(prefix, iri)
        .map_err(|e| prefixed_refusal("invalid provenance namespace", &e))?;
    let provenance = provenance_from_xml(data, &namespace)
        .map_err(|e| prefixed_refusal("provenance decode error", &e))?;
    provenance_to_py_dict(py, &provenance)
}

fn provenance_to_py_dict<'py>(
    py: Python<'py>,
    provenance: &ResultProvenance,
) -> PyResult<Bound<'py, PyDict>> {
    let dict = PyDict::new(py);
    dict.set_item("query_hash", provenance.query_hash.as_deref())?;
    dict.set_item("engine", provenance.engine.as_deref())?;
    Ok(dict)
}

/// A document can fail the two readers for different reasons.
struct ResultsRefusal<'a> {
    select: &'a crate::sparql::Error,
    ask: &'a crate::sparql::Error,
}

impl purrdf_lex::error::StructuredError for ResultsRefusal<'_> {
    fn visit<'a>(&'a self, visitor: &mut dyn purrdf_lex::error::ErrorVisitor<'a>) {
        use purrdf_lex::error::ErrorValue;
        visitor.variant("sparql-results-no-matching-form");
        visitor.value(Some("select"), ErrorValue::Cause(self.select));
        visitor.value(Some("ask"), ErrorValue::Cause(self.ask));
    }
}

fn results_refusal(
    py: Python<'_>,
    select: &crate::sparql::Error,
    ask: &crate::sparql::Error,
) -> PyErr {
    with_native_error(
        py,
        PyValueError::new_err(format!("SPARQL results parse error: {select}")),
        Some(&ResultsRefusal { select, ask }),
    )
}

/// Parse a SPARQL Results document (`json` or `xml`) into a Python tuple the
/// compat layer turns into a `Result`.
///
/// The result is one of:
/// * `("SELECT", variables: list[str], rows: list[list[term | None]])`
/// * `("ASK", boolean: bool)`
///
/// where each `term` is a native term object. Only JSON and XML are parseable
/// (the native crate has no CSV/TSV reader); CSV/TSV raise a `ValueError`. JSON/XML
/// aliases and media types, ASCII case and surrounding whitespace follow
/// `serialize_sparql_solutions`.
#[pyfunction]
#[pyo3(signature = (format, data))]
pub(crate) fn parse_sparql_results<'py>(
    py: Python<'py>,
    format: &str,
    data: &[u8],
) -> PyResult<Bound<'py, PyAny>> {
    let fmt = parse_format(format)?;
    match fmt {
        SparqlResultsFormat::Json => match from_json(data) {
            Ok(sol) => build_select_py(py, &sol),
            Err(select_err) => match from_json_boolean(data) {
                Ok(value) => build_ask_py(py, value),
                Err(ask) => Err(results_refusal(py, &select_err, &ask)),
            },
        },
        SparqlResultsFormat::Xml => match from_xml(data) {
            Ok(sol) => build_select_py(py, &sol),
            Err(select_err) => match from_xml_boolean(data) {
                Ok(value) => build_ask_py(py, value),
                Err(ask) => Err(results_refusal(py, &select_err, &ask)),
            },
        },
        SparqlResultsFormat::Csv | SparqlResultsFormat::Tsv => {
            Err(super::presentation::native_refusal(
                py,
                &crate::sparql::ResultsFormatError::no_reader(format, fmt),
            ))
        }
    }
}

/// Build the `("SELECT", variables, rows)` Python tuple from parsed solutions.
fn build_select_py<'py>(py: Python<'py>, sol: &ParsedSolutions) -> PyResult<Bound<'py, PyAny>> {
    let variables = PyList::new(py, &sol.variables)?;
    let rows = PyList::empty(py);
    for row in &sol.rows {
        let py_row = PyList::empty(py);
        for cell in row {
            match cell {
                None => py_row.append(py.None())?,
                Some(value) => {
                    let term = term_value_to_rdf(value.clone())?;
                    py_row.append(term_to_py(py, &term)?)?;
                }
            }
        }
        rows.append(py_row)?;
    }
    let tuple = PyTuple::new(
        py,
        [
            "SELECT".into_pyobject(py)?.into_any(),
            variables.into_any(),
            rows.into_any(),
        ],
    )?;
    Ok(tuple.into_any())
}

/// Build the `("ASK", boolean)` Python tuple.
fn build_ask_py(py: Python<'_>, value: bool) -> PyResult<Bound<'_, PyAny>> {
    let tuple = PyTuple::new(
        py,
        [
            "ASK".into_pyobject(py)?.into_any(),
            value.into_pyobject(py)?.to_owned().into_any(),
        ],
    )?;
    Ok(tuple.into_any())
}
