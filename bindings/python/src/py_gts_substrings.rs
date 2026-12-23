// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use purrdf::gts::{
    GtsJoinedSubstringRequest, GtsJoinedSubstringResult, GtsSubstringBatchLimits,
    GtsSubstringRequest, GtsSubstringResult, admit_gts_joined_substring_occurrences,
    admit_gts_substring_input, admit_gts_substring_probes,
    probe_gts_substring_plans as probe_plan_batch, probe_gts_substrings as search_batch,
    search_gts_joined_substrings as search_joined_batch,
};
use purrdf_gts::v2::{SubstringPlan, SubstringProbe, SubstringTarget, ValueName};
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PySequence};

use crate::py_gts::native_gts_error;
use crate::py_gts_summary::{HeldKeyRow, signature_inputs};
use crate::py_gts_view::PyGtsReadLimits;
use crate::py_store::presentation::native_error;
use crate::py_store::{GovernorArgs, PyCancellationToken, run_governed};

type TargetRow = (u64, u64, Option<u64>, [u8; 32], u64);
type RequestRow<'py> = (TargetRow, Bound<'py, PyBytes>, u64);
type SignatureRows = (Vec<HeldKeyRow>, Vec<Vec<u8>>);
type DictionaryInput<'py> = (
    String,
    PyRef<'py, crate::py_gts_sources::PyGtsSourceTerms>,
    u64,
);
type ValueInput<'py> = (String, Bound<'py, PyAny>, Bound<'py, PyAny>);
type StatementInput<'py> = (
    String,
    String,
    PyRef<'py, crate::py_gts_sources::PyGtsSourceTerms>,
    (Option<u64>, Option<u64>, Option<u64>),
    Option<u64>,
    Option<u64>,
);

/// Query the complete visible file with explicit binding and optional hit predicates.
/// Supply a 32-byte binding digest to restrict bindings and searches to one blob.
/// Supply search as (predicate IRI, literal bytes, probe credit per blob).
/// Supply statements as (occurrence IRI, count IRI, terms, component handles,
/// annotation predicate handle, annotation object handle).
/// Supply dictionary as (predicate IRI, terms, term handle) and values as
/// (predicate IRI, lower endpoint, upper endpoint) with typed source endpoints.
/// Set metered or a governor to receive the outcome, bound and receipts.
#[pyfunction]
#[pyo3(signature = (data, audience, query, binding_iri, *, indexed, read_limits, search=None, statements=None, binding_digest=None, dictionary=None, values=None, held_keys=None, trusted_keys=None,
    metered=false, fuel=None, deadline_ms=None, max_answers=None, max_intermediate_cells=None,
    max_scratch_bytes=None, max_remote_requests=None, max_live_bytes=None, max_udf_depth=None,
    unlimited_udf_depth=false, no_ceiling=false, cancel=None))]
#[expect(
    clippy::too_many_arguments,
    clippy::needless_pass_by_value,
    clippy::fn_params_excessive_bools,
    reason = "PyO3 extracts the tuple by value and exposes independent query and governor flags as keywords"
)]
pub(crate) fn query_gts_attachments<'py>(
    py: Python<'py>,
    data: &Bound<'py, PyBytes>,
    audience: &Bound<'py, PyBytes>,
    query: &str,
    binding_iri: &str,
    indexed: bool,
    read_limits: &PyGtsReadLimits,
    search: Option<(String, Bound<'py, PyBytes>, u64)>,
    statements: Option<StatementInput<'py>>,
    binding_digest: Option<&Bound<'py, PyBytes>>,
    dictionary: Option<DictionaryInput<'py>>,
    values: Option<ValueInput<'py>>,
    held_keys: Option<&Bound<'py, PySequence>>,
    trusted_keys: Option<&Bound<'py, PySequence>>,
    metered: bool,
    fuel: Option<u64>,
    deadline_ms: Option<u64>,
    max_answers: Option<u64>,
    max_intermediate_cells: Option<u64>,
    max_scratch_bytes: Option<u64>,
    max_remote_requests: Option<u64>,
    max_live_bytes: Option<u64>,
    max_udf_depth: Option<u64>,
    unlimited_udf_depth: bool,
    no_ceiling: bool,
    cancel: Option<&PyCancellationToken>,
) -> PyResult<Bound<'py, PyDict>> {
    let (data, audience, limits) = (data.as_bytes(), audience.as_bytes(), read_limits.inner);
    let (held, trusted) = signature_rows(held_keys, trusted_keys)?;
    let signatures = signature_inputs(&held, &trusted)?;
    let search = search
        .as_ref()
        .map(|(iri, bytes, credit)| purrdf::gts::AttachmentSearch {
            iri,
            literal: bytes.as_bytes(),
            probe_limit: *credit,
            max_bytes: limits.total_decoded_bytes,
            max_matches: limits.rows,
        });
    let statements = if let Some((
        occurrence_iri,
        count_iri,
        terms,
        components,
        predicate,
        object,
    )) = &statements
    {
        let pattern = terms
            .0
            .statement_pattern((*components).into(), [*predicate, *object])
            .map_err(native_gts_error)?;
        Some(purrdf::gts::StatementRelations {
            occurrence_iri,
            count_iri,
            operands: terms.0.fold(),
            pattern,
            payload_limit: limits.total_decoded_bytes as u64,
            location_limit: limits.rows as u64,
        })
    } else {
        None
    };
    let binding = if let Some(bytes) = binding_digest {
        Some(purrdf_gts::v2::BindingQuery {
            digest: crate::py_gts_summary::digest(bytes.as_bytes(), "binding_digest")?,
            payload_limit: limits.total_decoded_bytes as u64,
            location_limit: limits.rows as u64,
        })
    } else {
        None
    };
    let dictionary = if let Some((iri, terms, term)) = &dictionary {
        Some((
            iri.as_str(),
            terms.0.fold(),
            terms.0.handle(*term).map_err(native_gts_error)?,
        ))
    } else {
        None
    };
    let endpoints;
    let values = if let Some((iri, low, high)) = &values {
        use crate::py_gts_sources::Endpoint;
        endpoints = [Endpoint::parse(low)?, Endpoint::parse(high)?];
        Some((iri.as_str(), endpoints.each_ref().map(Endpoint::value)))
    } else {
        None
    };
    let relations = purrdf::gts::AttachmentRelations {
        binding_iri,
        binding,
        search,
        statements,
        dictionary,
        values,
        indexed,
    };
    let args = GovernorArgs {
        fuel,
        deadline_ms,
        max_answers,
        max_intermediate_cells,
        max_scratch_bytes,
        max_remote_requests,
        max_live_bytes,
        max_udf_depth,
        unlimited_udf_depth,
        no_ceiling,
    };
    if metered || cancel.is_some() || args != GovernorArgs::default() {
        let answer = run_governed(py, args, cancel, |governors| {
            Ok(purrdf::gts::query_gts_attachments_governed(
                data,
                audience,
                limits,
                &signatures,
                relations,
                query,
                governors,
            ))
        })?
        .map_err(|cause| native_error(py, &cause))?;
        return crate::py_native_fields::inspect(py, &answer);
    }
    let answer = py
        .detach(|| {
            purrdf::gts::query_gts_attachments(
                data,
                audience,
                limits,
                &signatures,
                relations,
                query,
            )
        })
        .map_err(|cause| native_error(py, &cause))?;
    crate::py_native_fields::inspect(py, &answer)
}

fn target_from_row((segment, position, member, digest, length): TargetRow) -> SubstringTarget {
    SubstringTarget {
        segment,
        position,
        member,
        name: ValueName { digest, length },
    }
}

fn plan_dict(py: Python<'_>, plan: SubstringPlan) -> PyResult<Bound<'_, PyDict>> {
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
    out.set_item("decision", plan.decision.as_str())?;
    out.set_item("index_id", plan.index_id.map(|id| PyBytes::new(py, &id)))?;
    out.set_item("signer", plan.signer.map(|id| PyBytes::new(py, &id)))?;
    Ok(out)
}

fn result_dict(py: Python<'_>, result: GtsSubstringResult) -> PyResult<Bound<'_, PyDict>> {
    let out = plan_dict(py, result.search.plan)?;
    out.set_item("coverage", result.coverage())?;
    out.set_item("body_bytes", result.body_bytes())?;
    out.set_item("matches", result.matches)?;
    Ok(out)
}

fn signature_rows(
    held: Option<&Bound<'_, PySequence>>,
    trusted: Option<&Bound<'_, PySequence>>,
) -> PyResult<SignatureRows> {
    let held = held
        .map(|keys| keys.as_any().extract())
        .transpose()?
        .unwrap_or_default();
    let trusted = trusted
        .map(|keys| keys.as_any().extract())
        .transpose()?
        .unwrap_or_default();
    Ok((held, trusted))
}

/// Return ordered filter decisions for one literal and one immutable GTS image.
///
/// Each request supplies an exact target and its filter test limit. The read's
/// item ceiling counts all requests, including repetitions. The output limit
/// counts P1 encoded decision bytes. Exact fit succeeds. A read, item or output
/// refusal raises a native error without a partial list.
#[pyfunction]
#[pyo3(signature = (data, audience, requests, literal, *, read_limits, output_limit, held_keys=None, trusted_keys=None))]
#[expect(
    clippy::too_many_arguments,
    clippy::needless_pass_by_value,
    reason = "PyO3 supplies the public keyword arguments and read-limit class guard"
)]
pub(crate) fn probe_gts_substring_plans<'py>(
    py: Python<'py>,
    data: &Bound<'py, PyBytes>,
    audience: &Bound<'py, PyBytes>,
    requests: &Bound<'py, PySequence>,
    literal: &Bound<'py, PyBytes>,
    read_limits: PyRef<'_, PyGtsReadLimits>,
    output_limit: u64,
    held_keys: Option<&Bound<'py, PySequence>>,
    trusted_keys: Option<&Bound<'py, PySequence>>,
) -> PyResult<Vec<Bound<'py, PyDict>>> {
    let (data, audience, literal, limits) = (
        data.as_bytes(),
        audience.as_bytes(),
        literal.as_bytes(),
        read_limits.inner,
    );
    let count = requests.len()?;
    admit_gts_substring_probes(count, limits).map_err(|error| native_error(py, &error))?;
    admit_gts_substring_input(data.len(), limits).map_err(|error| native_error(py, &error))?;
    let (held, trusted) = signature_rows(held_keys, trusted_keys)?;
    let signatures = signature_inputs(&held, &trusted)?;
    let mut probes = Vec::new();
    probes.try_reserve_exact(count).map_err(native_gts_error)?;
    for index in 0..count {
        let (row, probe_limit) = requests.get_item(index)?.extract()?;
        probes.push(SubstringProbe {
            target: target_from_row(row),
            probe_limit,
        });
    }
    let plans = py
        .detach(|| {
            probe_plan_batch(
                data,
                audience,
                &probes,
                literal,
                limits,
                &signatures,
                output_limit,
            )
        })
        .map_err(|error| native_error(py, &error))?;
    plans.into_iter().map(|plan| plan_dict(py, plan)).collect()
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
    let (held_keys, trusted_keys) = signature_rows(held_keys, trusted_keys)?;
    let signatures = signature_inputs(&held_keys, &trusted_keys)?;
    let mut rows = Vec::new();
    rows.try_reserve_exact(count).map_err(native_gts_error)?;
    for index in 0..count {
        rows.push(requests.get_item(index)?.extract::<RequestRow<'py>>()?);
    }
    let mut batch = Vec::new();
    batch.try_reserve_exact(count).map_err(native_gts_error)?;
    for (target, literal, probe_limit) in &rows {
        batch.push(GtsSubstringRequest {
            target: target_from_row(*target),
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

fn joined_result_dict(
    py: Python<'_>,
    result: GtsJoinedSubstringResult,
) -> PyResult<Bound<'_, PyDict>> {
    let out = PyDict::new(py);
    out.set_item(
        "coverage",
        if result.scanned_bytes.is_some() {
            "scanned"
        } else {
            "incomplete"
        },
    )?;
    out.set_item("body_bytes", result.scanned_bytes.unwrap_or(0))?;
    out.set_item("matches", result.matches)?;
    Ok(out)
}

/// Search exact occurrence streams in one GTS image. Each request is
/// `(targets, literal)`, with ordered targets in the same format as
/// `probe_gts_substrings`. Repeated targets occupy each supplied position.
/// The caller authenticates the audience and supplies the reconstruction order.
///
/// Read limits also bound occurrence entries and total scanned bytes.
/// `max_requests` and `max_matches` bound results and exact offsets across
/// the batch. Missing occurrences yield incomplete coverage and no offsets.
/// A read or batch refusal raises a native error without a partial result.
#[pyfunction]
#[pyo3(signature = (data, audience, requests, *, read_limits, max_requests, max_matches, held_keys=None, trusted_keys=None))]
#[expect(
    clippy::too_many_arguments,
    clippy::needless_pass_by_value,
    reason = "PyO3 supplies the public keyword arguments and read-limit class guard"
)]
pub(crate) fn search_gts_joined_substrings<'py>(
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
    let (data, audience, limits) = (data.as_bytes(), audience.as_bytes(), read_limits.inner);
    let count = requests.len()?;
    batch_limits
        .admit_requests(count)
        .map_err(|diagnostic| native_error(py, &diagnostic))?;
    admit_gts_substring_input(data.len(), limits)
        .map_err(|diagnostic| native_error(py, &diagnostic))?;
    let mut remaining = limits.items;
    let mut rows = Vec::new();
    rows.try_reserve_exact(count).map_err(native_gts_error)?;
    for index in 0..count {
        let (targets, literal) = requests
            .get_item(index)?
            .extract::<(Bound<'py, PySequence>, Bound<'py, PyBytes>)>()?;
        let target_count = targets.len()?;
        admit_gts_joined_substring_occurrences(&mut remaining, target_count)
            .map_err(|diagnostic| native_error(py, &diagnostic))?;
        let mut occurrences = Vec::new();
        occurrences
            .try_reserve_exact(target_count)
            .map_err(native_gts_error)?;
        for target in 0..target_count {
            occurrences.push(target_from_row(targets.get_item(target)?.extract()?));
        }
        rows.push((occurrences, literal));
    }
    let (held_keys, trusted_keys) = signature_rows(held_keys, trusted_keys)?;
    let signatures = signature_inputs(&held_keys, &trusted_keys)?;
    let mut batch = Vec::new();
    batch.try_reserve_exact(count).map_err(native_gts_error)?;
    for (targets, literal) in &rows {
        batch.push(GtsJoinedSubstringRequest {
            targets,
            literal: literal.as_bytes(),
        });
    }
    let results = py
        .detach(|| search_joined_batch(data, audience, &batch, limits, &signatures, batch_limits))
        .map_err(|diagnostic| native_error(py, &diagnostic))?;
    results
        .into_iter()
        .map(|result| joined_result_dict(py, result))
        .collect()
}
