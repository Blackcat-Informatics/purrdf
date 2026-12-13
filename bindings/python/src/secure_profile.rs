// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The versioned secure profiles, read through the shared string boundary.
//!
//! `secure_profiles()` returns every profile's identifier, version, network policy,
//! budgets and refusal rules as one JSON array; `secure_profile_admit` selects a
//! profile by identifier and version, applies a JSON object of lowered budgets and
//! returns the admitted profile. A refusal raises `ValueError` whose message begins
//! with the refusal's stable code. No profile applies unless a caller selects one.
//!
//! Admission returns the limits and bounds no operation: the host passes the admitted
//! ceilings to the query, reasoning or GTS import it runs. Only a document request or
//! RDF input options that name the document ingestion profile apply it themselves.

use pyo3::exceptions::{PyOverflowError, PyValueError};
use pyo3::prelude::*;

use crate::py_store::presentation;

/// Every secure profile at its defaults, as a JSON array.
#[pyfunction]
fn secure_profiles() -> String {
    purrdf_validate::profile::describe_all_json()
}

/// Select profile `id` at `version`, apply `request` (a JSON object of budget names to
/// lowered values) and return the admitted profile as a JSON object.
///
/// Raises `ValueError` for an unknown identifier or version, an unknown budget, a budget
/// above its ceiling and a malformed request; the exception keeps the refusal as
/// `native_cause` and `native_cause_json`. A version beyond the 64-bit range is an
/// unsupported version, not an `OverflowError`.
#[pyfunction]
#[pyo3(signature = (id, version, request = None))]
fn secure_profile_admit(
    py: Python<'_>,
    id: &str,
    version: &Bound<'_, PyAny>,
    request: Option<&str>,
) -> PyResult<String> {
    let version = match version.extract::<i64>() {
        Ok(version) => version,
        Err(error) if error.is_instance_of::<PyOverflowError>(py) => {
            if version.lt(0)? {
                i64::MIN
            } else {
                i64::MAX
            }
        }
        Err(error) => return Err(error),
    };
    purrdf_validate::profile::admit_json(id, version, request.unwrap_or("")).map_err(|refusal| {
        presentation::with_native_error(
            py,
            PyValueError::new_err(refusal.to_string()),
            Some(&refusal),
        )
    })
}

pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(secure_profiles, m)?)?;
    m.add_function(wrap_pyfunction!(secure_profile_admit, m)?)?;
    Ok(())
}
