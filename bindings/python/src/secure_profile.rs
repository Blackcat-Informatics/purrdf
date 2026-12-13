// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The versioned secure profiles, read through the shared string boundary.
//!
//! `secure_profiles()` returns every profile's identifier, version, network policy,
//! budgets and refusal rules as one JSON array; `secure_profile_admit` selects a
//! profile by identifier and version, applies a JSON object of lowered budgets and
//! returns the admitted profile. A refusal raises `ValueError` whose message begins
//! with the refusal's stable code. No profile applies unless a caller selects one.

use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;

/// Every secure profile at its defaults, as a JSON array.
#[pyfunction]
fn secure_profiles() -> String {
    purrdf_validate::profile::describe_all_json()
}

/// Select profile `id` at `version`, apply `request` (a JSON object of budget names to
/// lowered values) and return the admitted profile as a JSON object.
///
/// Raises `ValueError` for an unknown identifier or version, an unknown budget, a budget
/// above its ceiling and a malformed request.
#[pyfunction]
#[pyo3(signature = (id, version, request = None))]
fn secure_profile_admit(id: &str, version: u32, request: Option<&str>) -> PyResult<String> {
    purrdf_validate::profile::admit_json(id, version, request.unwrap_or(""))
        .map_err(|refusal| PyValueError::new_err(refusal.to_string()))
}

pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(secure_profiles, m)?)?;
    m.add_function(wrap_pyfunction!(secure_profile_admit, m)?)?;
    Ok(())
}
