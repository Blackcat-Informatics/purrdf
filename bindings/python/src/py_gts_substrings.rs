// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use purrdf::gts::{
    GtsSubstringBatchLimits, GtsSubstringRequest, GtsSubstringResult,
    probe_gts_substrings as search_batch,
};
use purrdf_gts::v2::{SubstringTarget, ValueName};
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PySequence};

use crate::py_gts::native_gts_error;
use crate::py_gts_summary::{HeldKeyRow, signature_inputs};
use crate::py_gts_view::PyGtsReadLimits;
use crate::py_store::presentation::native_error;

type TargetRow = (u64, u64, Option<u64>, [u8; 32], u64);
type RequestRow<'py> = (TargetRow, Bound<'py, PyBytes>, u64);

fn result_dict(py: Python<'_>, result: GtsSubstringResult) -> PyResult<Bound<'_, PyDict>> {
    let plan = result.search.plan;
    let target = plan.target;
    let out = PyDict::new(py);
    out.set_item(
        "target",
        (
            target.segment,
            target.position,
            target.member,
            PyBytes::new(py, &target.name.digest),
            target.name.length,
        ),
    )?;
    out.set_item("decision", result.decision())?;
    out.set_item("index_id", plan.index_id.map(|id| PyBytes::new(py, &id)))?;
    out.set_item("signer", plan.signer.map(|id| PyBytes::new(py, &id)))?;
    out.set_item("coverage", result.coverage())?;
    out.set_item("body_bytes", result.body_bytes())?;
    out.set_item("matches", result.matches)?;
    Ok(out)
}

/// Probe verified clear blobs and chunks in one GTS image under the caller's
/// audience and trust inputs. Each request is `(target, literal, probe_limit)`,
/// where the target is
/// `(segment, position, member, digest, length)`. Supply a 32-byte unit
/// digest and use `None` for a standalone blob or chunk frame. An invalid
/// digest length raises `ValueError` before the image is read.
///
/// `probe_limit` bounds each request's filter tests. Exceeding it can leave
/// the decision `unknown` and still allow an exact scan of an available body.
/// `read_limits.total_decoded_bytes` bounds cumulative exact-scan bytes, and
/// `max_matches` bounds returned offsets. The batch count is checked before
/// row or key extraction. The function returns results in request order.
/// Read and batch limit refusals raise native GTS errors.
#[pyfunction]
#[pyo3(signature = (data, audience, requests, *, read_limits, max_requests, max_matches, held_keys=None, trusted_keys=None))]
#[expect(
    clippy::too_many_arguments,
    clippy::needless_pass_by_value,
    reason = "PyO3 supplies the public keyword arguments and read-limit class guard"
)]
pub(crate) fn probe_gts_substrings<'py>(
    py: Python<'py>,
    data: &Bound<'py, PyBytes>,
    audience: &Bound<'py, PyBytes>,
    requests: &Bound<'py, PySequence>,
    read_limits: PyRef<'_, PyGtsReadLimits>,
    max_requests: usize,
    max_matches: usize,
    held_keys: Option<&Bound<'py, PySequence>>,
    trusted_keys: Option<&Bound<'py, PySequence>>,
) -> PyResult<Vec<Bound<'py, PyDict>>> {
    let batch_limits = GtsSubstringBatchLimits {
        max_requests,
        max_matches,
    };
    let count = requests.len()?;
    batch_limits
        .admit_requests(count)
        .map_err(|diagnostic| native_error(py, &diagnostic))?;
    let held_keys: Vec<HeldKeyRow> = held_keys
        .map(|keys| keys.as_any().extract())
        .transpose()?
        .unwrap_or_default();
    let trusted_keys: Vec<Vec<u8>> = trusted_keys
        .map(|keys| keys.as_any().extract())
        .transpose()?
        .unwrap_or_default();
    let signatures = signature_inputs(&held_keys, &trusted_keys)?;
    let mut rows = Vec::new();
    rows.try_reserve_exact(count).map_err(native_gts_error)?;
    for index in 0..count {
        rows.push(requests.get_item(index)?.extract::<RequestRow<'py>>()?);
    }
    let mut batch = Vec::new();
    batch.try_reserve_exact(count).map_err(native_gts_error)?;
    for ((segment, position, member, name, length), literal, probe_limit) in &rows {
        batch.push(GtsSubstringRequest {
            target: SubstringTarget {
                segment: *segment,
                position: *position,
                member: *member,
                name: ValueName {
                    digest: *name,
                    length: *length,
                },
            },
            literal: literal.as_bytes(),
            probe_limit: *probe_limit,
        });
    }
    let (data, audience, limits) = (data.as_bytes(), audience.as_bytes(), read_limits.inner);
    let results = py
        .detach(|| search_batch(data, audience, &batch, limits, &signatures, batch_limits))
        .map_err(|diagnostic| native_error(py, &diagnostic))?;
    results
        .into_iter()
        .map(|result| result_dict(py, result))
        .collect()
}
