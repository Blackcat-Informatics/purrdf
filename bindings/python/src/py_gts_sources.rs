// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use purrdf::gts::authenticated_gts_read_limits_v1;
use purrdf_gts::reader::GtsReadLimitError;
use purrdf_gts::v2::{
    BindingSourceProbe, Referent, SourceIndexRequest, SourceSelection, SourceSelectionProbe,
    TypedValue, select_source_index,
};
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PyList, PyString, PyTuple};

use crate::py_gts::native_gts_error;
use crate::py_gts_summary::{HeldKeyRow, digest, signature_inputs};
use crate::py_gts_view::PyGtsReadLimits;

enum Endpoint<'py> {
    Scalar(TypedValue<'static>),
    Octets(Bound<'py, PyBytes>),
}

impl<'py> Endpoint<'py> {
    fn parse(value: &Bound<'py, PyAny>) -> PyResult<Self> {
        let (kind, value): (Bound<'py, PyString>, Bound<'py, PyAny>) = value.extract()?;
        let scalar = match kind.to_str()? {
            "boolean" => TypedValue::Boolean(value.extract()?),
            "unsigned" => TypedValue::Unsigned(value.extract()?),
            "integer" => TypedValue::Integer(value.extract()?),
            "time" => {
                let (seconds, nanoseconds) = value.extract()?;
                TypedValue::Time {
                    seconds,
                    nanoseconds,
                }
            }
            "octets" => return Ok(Self::Octets(value.extract()?)),
            kind => {
                return Err(PyValueError::new_err(format!(
                    "unknown typed value kind {kind:?}"
                )));
            }
        };
        Ok(Self::Scalar(scalar))
    }

    fn value(&self) -> TypedValue<'_> {
        match self {
            Self::Scalar(value) => *value,
            Self::Octets(bytes) => TypedValue::Octets(bytes.as_bytes()),
        }
    }
}

enum Probe<'py> {
    Iri(Bound<'py, PyString>),
    Blank(u64, Bound<'py, PyBytes>),
    Referent(Referent),
    Declaration([u8; 32]),
    Range([Endpoint<'py>; 2]),
}

impl<'py> Probe<'py> {
    fn parse(test: &Bound<'py, PyTuple>) -> PyResult<Self> {
        let kind = test.get_item(0)?.cast_into::<PyString>()?;
        let kind = kind.to_str()?;
        Ok(match kind {
            "iri" => {
                let (_, text): (Bound<'py, PyString>, _) = test.extract()?;
                Self::Iri(text)
            }
            "blank" => {
                let (_, segment, label): (Bound<'py, PyString>, _, _) = test.extract()?;
                Self::Blank(segment, label)
            }
            "blob" | "frame" | "state" | "declaration" => {
                let (_, identifier): (Bound<'py, PyString>, Bound<'py, PyBytes>) =
                    test.extract()?;
                let id = digest(identifier.as_bytes(), "a source identifier")?;
                match kind {
                    "blob" => Self::Referent(Referent::Blob(id)),
                    "frame" => Self::Referent(Referent::Frame(id)),
                    "state" => Self::Referent(Referent::State(id)),
                    _ => Self::Declaration(id),
                }
            }
            "range" => {
                let (_, lower, upper): (
                    Bound<'py, PyString>,
                    Bound<'py, PyAny>,
                    Bound<'py, PyAny>,
                ) = test.extract()?;
                Self::Range([Endpoint::parse(&lower)?, Endpoint::parse(&upper)?])
            }
            kind => {
                return Err(PyValueError::new_err(format!(
                    "unknown source test {kind:?}"
                )));
            }
        })
    }

    fn native(&self) -> PyResult<SourceSelectionProbe<'_>> {
        let binding = match self {
            Self::Iri(text) => BindingSourceProbe::TermIri(text.to_str()?),
            Self::Blank(segment, label) => BindingSourceProbe::TermBlank {
                segment: *segment,
                label: label.as_bytes(),
            },
            Self::Referent(value) => BindingSourceProbe::Referent(value),
            Self::Declaration(id) => BindingSourceProbe::Declaration(id),
            Self::Range([lower, upper]) => {
                return Ok(SourceSelectionProbe::TypedValue([
                    lower.value(),
                    upper.value(),
                ]));
            }
        };
        Ok(SourceSelectionProbe::Binding(binding))
    }
}

fn result_dict(py: Python<'_>, result: SourceSelection) -> PyResult<Bound<'_, PyDict>> {
    let out = PyDict::new(py);
    let plan = result.plan;
    out.set_item("segment", result.segment)?;
    out.set_item("position", result.position)?;
    out.set_item("family", result.family as u64)?;
    out.set_item("decision", plan.decision.label())?;
    out.set_item("first_frame", plan.first_frame)?;
    out.set_item("frame_count", plan.frame_count)?;
    out.set_item(
        "locations",
        PyList::new(py, plan.locations.into_iter().map(<(u64, u64)>::from))?,
    )?;
    out.set_item("index_id", plan.index_id.map(|id| PyBytes::new(py, &id)))?;
    out.set_item("signer", plan.signer.map(|id| PyBytes::new(py, &id)))?;
    Ok(out)
}

/// Select a clear source index at `(segment, position)` in an immutable image.
///
/// Binding tests accept `("iri", text)`, `("blank", segment, label)`, or one
/// of `("blob", id)`, `("frame", id)`, `("state", id)` and
/// `("declaration", id)`. Typed value tests accept `("range", lower, upper)`.
/// Each endpoint is a pair of a kind and a value. Kinds are `"boolean"`,
/// `"unsigned"`, `"integer"`, `"time"` and `"octets"`. A time value is a
/// pair of seconds and nanoseconds. Octets and labels are bytes. All digests
/// are 32 bytes. The caller authenticates the audience and verifies surviving
/// records. Missing evidence or an exceeded probe limit returns a full scan.
#[pyfunction]
#[pyo3(signature = (data, audience, target, test, *, read_limits, payload_limit, location_limit, held_keys=Vec::new(), trusted_keys=Vec::new()))]
#[expect(
    clippy::needless_pass_by_value,
    clippy::too_many_arguments,
    reason = "PyO3 extracts the host request and trust inputs"
)]
#[expect(
    clippy::result_large_err,
    reason = "preserve the native read error across detachment without another allocation"
)]
pub(crate) fn select_gts_source_index<'py>(
    py: Python<'py>,
    data: &Bound<'py, PyBytes>,
    audience: &Bound<'py, PyBytes>,
    target: (u64, u64),
    test: &Bound<'py, PyTuple>,
    read_limits: PyRef<'_, PyGtsReadLimits>,
    payload_limit: u64,
    location_limit: u64,
    held_keys: Vec<HeldKeyRow>,
    trusted_keys: Vec<Vec<u8>>,
) -> PyResult<Bound<'py, PyDict>> {
    let (data, audience, limits) = (data.as_bytes(), audience.as_bytes(), read_limits.inner);
    if data.len() > limits.encoded_input_bytes {
        return Err(native_gts_error(GtsReadLimitError::input(
            data.len(),
            limits,
        )));
    }
    let probe = Probe::parse(test)?;
    let request = SourceIndexRequest {
        segment: target.0,
        position: target.1,
        probe: probe.native()?,
        payload_limit,
        location_limit,
    };
    let signatures = signature_inputs(&held_keys, &trusted_keys)?;
    let result = py
        .detach(|| {
            select_source_index(
                data,
                authenticated_gts_read_limits_v1(limits),
                &signatures,
                None,
                audience,
                request,
            )
        })
        .map_err(native_gts_error)?;
    result_dict(py, result)
}
