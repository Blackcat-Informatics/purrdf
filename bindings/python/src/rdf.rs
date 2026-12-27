// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! PyO3 bindings for `purrdf` — the `purrdf` Python extension module.
//!
//! # Kernel-clean separation
//!
//! This module lives in `bindings/python`, not in the `purrdf` Rust crate. The
//! Rust kernel stays PyO3-free; this binding crate owns the CPython ABI and
//! delegates into the public Rust APIs.

use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;

use crate::{loss, statements};

/// Project the OWL axiom-annotation downcast → the RDF 1.2 / RDF* lead form.
///
/// The native (no Jena, no Docker, no SPARQL) replacement for the Jena codec on
/// the `purrdf regenerate` / `check-generated` statement path.
#[pyfunction]
fn project_statements_rdf12(py: Python<'_>, owl_ttl: &str) -> PyResult<String> {
    py.detach(|| statements::project_owl_to_rdf12(owl_ttl))
        .map_err(|e| PyValueError::new_err(e.to_string()))
}

/// Normalize the RDF 1.2 / RDF* lead form → the OWL axiom-annotation normal form.
///
/// Used by the round-trip isomorphism proof (the normal form rdflib can parse).
#[pyfunction]
fn normalize_rdf12_to_owl(py: Python<'_>, rdf12_ttl: &str) -> PyResult<String> {
    py.detach(|| statements::normalize_rdf12_to_owl(rdf12_ttl))
        .map_err(|e| PyValueError::new_err(e.to_string()))
}

/// The enumerable loss registry as deterministic JSON (C0): every registered
/// `(from, to)` pair this crate knows a loss profile for — the RDF↔GTS
/// directions, every non-identity syntax/projection transcode pair, and the
/// `("shacl", "json-schema")` shapes projection.
///
/// Mirrors the committed `generated/transcode-loss-matrix.json` artifact so
/// Python consumers read the same enumerated, intentional conversion losses
/// the Rust fidelity gate enforces.
#[pyfunction]
fn loss_matrix_json() -> String {
    loss::loss_matrix_json()
}

/// The machine-readable RDF↔GTS-only loss matrix as deterministic JSON (C0).
///
/// Mirrors the committed `generated/rdf-loss-matrix.json` artifact — the
/// narrower two-direction view (RDF 1.2 dataset IR ↔ GTS transport), not the
/// full enumerable registry (see [`loss_matrix_json`]).
#[pyfunction]
fn rdf_gts_loss_matrix_json() -> String {
    loss::rdf_gts_loss_matrix_json()
}

/// Canonical, review-friendly Turtle serialization over the purrdf IR (
/// Task 9) — the native replacement for rdflib `longturtle` in `purrdf normalize`.
///
/// `extra_prefixes` is the project's standard prefix set; only prefixes the
/// document actually uses appear in the header. The output is a pure function of
/// the graph (canonical blank-node handling), so re-running is idempotent.
#[pyfunction]
#[pyo3(signature = (turtle_bytes, extra_prefixes=Vec::new()))]
#[allow(clippy::needless_pass_by_value)] // binding ABI receives owned values
fn canonicalize_turtle(
    py: Python<'_>,
    turtle_bytes: &[u8],
    extra_prefixes: Vec<(String, String)>,
) -> PyResult<Vec<u8>> {
    py.detach(|| crate::turtle_normalize::canonical_turtle(turtle_bytes, &extra_prefixes))
        .map(String::into_bytes)
        .map_err(|error| PyValueError::new_err(error.to_string()))
}

/// Register the `purrdf` surface on a Python module.
///
/// Called by the unified `purrdf_native` cdylib to populate the
/// `purrdf_native.rdf` submodule; the legacy `import purrdf` name resolves to
/// that same submodule object via a Python shim.
pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(project_statements_rdf12, m)?)?;
    m.add_function(wrap_pyfunction!(normalize_rdf12_to_owl, m)?)?;
    m.add_function(wrap_pyfunction!(loss_matrix_json, m)?)?;
    m.add_function(wrap_pyfunction!(rdf_gts_loss_matrix_json, m)?)?;
    m.add_function(wrap_pyfunction!(canonicalize_turtle, m)?)?;
    crate::py_jsonld::register(m)?;
    // The native Store / SPARQL / parse / canonicalize surface.
    crate::py_store::register(m)?;
    // Deterministic graph/tabular/research-object archive projection and lift surfaces.
    crate::py_projection::register(m)?;
    crate::py_yaml_source::register(m)?;
    // The native RDF → GTS producer surface (snapshot author + compile_gts) and
    // the `PyRdfDataset` Arc handle (Task 8 / C7).
    crate::py_gts::register(m)?;
    // The native GTS fold-view and database export surface.
    crate::py_gts_view::register(m)?;
    // The native SSSOM codec surface (parse + validate + RDF serialize) that
    // replaces the external `sssom` package on the mapping-compile path.
    crate::py_sssom::register(m)?;
    // The stable names the `xpath_regex` keyword accepts.
    crate::xpath_regex::register(m)?;
    // The versioned secure profiles.
    crate::secure_profile::register(m)?;
    Ok(())
}
