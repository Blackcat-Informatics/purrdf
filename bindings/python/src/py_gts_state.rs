// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Python callbacks for a single synchronous working-state lookup.

use crate::py_gts::native_gts_error;
use crate::py_gts_summary::{HeldKeyRow, digest, signature_inputs};
use crate::py_gts_view::PyGtsReadLimits;
use purrdf::gts::authenticated_gts_read_limits_v1;
use purrdf::model::layout::Value;
use purrdf_gts::reader::GtsReadLimitError;
use purrdf_gts::v2::state::{
    Bank, Charges, Disclosure, Error, Membership, Meter, PageGrant, RangePin,
    host::{
        Callbacks, MAX_PROOF_BYTES, Query, ReceiptEvidence, ReceiptScope, SecretArray, Trusted,
        Verified,
    },
};
use pyo3::exceptions::{PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyBytes, PyDict, PyString};

struct Host<'a, 'py>(&'a Bound<'py, PyAny>);

fn identifier(record: &Bound<'_, PyAny>, name: &str) -> PyResult<[u8; 32]> {
    digest(record.get_item(name)?.cast::<PyBytes>()?.as_bytes(), name)
}

fn allowance(value: &Bound<'_, PyAny>) -> PyResult<Option<u64>> {
    if value.is_instance_of::<PyBool>() {
        return Err(PyTypeError::new_err(
            "expected a nonnegative integer or None for a custody count or token",
        ));
    }
    value.extract()
}

fn acknowledged(value: &Bound<'_, PyAny>) -> PyResult<()> {
    if !value.is_none() {
        return Err(PyTypeError::new_err(
            "synchronous custody callback must return None",
        ));
    }
    Ok(())
}

impl Callbacks for Host<'_, '_> {
    type Exception = PyErr;

    fn authorize(&self, grant: &PageGrant, scope: Disclosure) -> PyResult<bool> {
        let py = self.0.py();
        let (kind, position, index) = scope.operands();
        self.0
            .call_method1(
                "authorize",
                (
                    PyBytes::new(py, &grant.decision.head.identifier),
                    PyBytes::new(py, &grant.audience),
                    PyBytes::new(py, &grant.file.identity),
                    grant.file.length,
                    PyBytes::new(py, &grant.file.validator),
                    kind,
                    position,
                    index,
                ),
            )?
            .extract()
    }

    fn fetch(&self, pin: RangePin, at: u64, output: &mut [u8]) -> PyResult<Option<RangePin>> {
        let py = self.0.py();
        let result = self.0.call_method1(
            "fetch",
            (
                PyBytes::new(py, &pin.identity),
                pin.length,
                PyBytes::new(py, &pin.validator),
                at,
                output.len(),
            ),
        )?;
        if result.is_none() {
            return Ok(None);
        }
        let observed = RangePin {
            identity: identifier(&result, "identity")?,
            length: result.get_item("length")?.extract()?,
            validator: identifier(&result, "validator")?,
        };
        if observed != pin {
            return Ok(Some(observed));
        }
        let data = result.get_item("data")?;
        let body = data.cast::<PyBytes>()?.as_bytes();
        if body.len() < output.len() {
            return Ok(None);
        }
        if body.len() != output.len() {
            return Err(PyValueError::new_err("excess range response bytes"));
        }
        output.copy_from_slice(body);
        Ok(Some(observed))
    }

    fn key(&self, name: [u8; 32]) -> PyResult<Option<SecretArray<u8, 32>>> {
        let value = self
            .0
            .call_method1("key", (PyBytes::new(self.0.py(), &name),))?;
        if value.is_none() {
            return Ok(None);
        }
        let mut key = SecretArray::new([0; 32]);
        let data = value.cast::<PyBytes>()?.as_bytes();
        if data.len() != 32 {
            return Err(PyValueError::new_err("invalid epoch key length"));
        }
        key.copy_from_slice(data);
        Ok(Some(key))
    }

    fn remaining(&self) -> PyResult<Option<u64>> {
        allowance(&self.0.call_method0("remaining")?)
    }
    fn opening(&self) -> PyResult<Option<u64>> {
        allowance(&self.0.call_method0("opening")?)
    }
    fn verified(&self, token: u64) -> PyResult<()> {
        acknowledged(&self.0.call_method1("verified", (token,))?)
    }
    fn report(&self, remaining: Option<u64>, lost: Option<Bank>) -> PyResult<()> {
        acknowledged(
            &self
                .0
                .call_method1("report", (remaining, lost.map(|bank| bank as u8)))?,
        )
    }
}

fn result_dict<'py>(py: Python<'py>, result: Verified<'_>) -> PyResult<Bound<'py, PyDict>> {
    let out = PyDict::new(py);
    match result {
        Verified::Proof(bytes) => out.set_item("proof", PyBytes::new(py, bytes))?,
        Verified::Page(page) => {
            out.set_item("decision", PyBytes::new(py, &page.decision))?;
            out.set_item("coordinate", page.coordinate)?;
            out.set_item("bank", page.selected.bank as u8)?;
            out.set_item("generation", page.selected.generation)?;
            out.set_item("identifier", PyBytes::new(py, &page.selected.identifier))?;
            out.set_item("data", PyBytes::new(py, page.bytes()))?;
        }
        Verified::Field(value) => match value {
            None => out.set_item("value", py.None())?,
            Some(Value::Boolean(v)) => out.set_item("value", v)?,
            Some(Value::Scaled(v)) => out.set_item("value", v)?,
            Some(Value::Signed(v)) => out.set_item("value", v)?,
            Some(Value::Unsigned(v) | Value::Reference(v) | Value::Enum(v)) => {
                out.set_item("value", v)?;
            }
            Some(Value::Bytes(v)) => out.set_item("value", PyBytes::new(py, v))?,
            Some(_) => return Err(native_gts_error(Error::Unsupported)),
        },
    }
    Ok(out)
}

/// Read a pinned page or field, or produce a proof under a full recovery
/// grant. Pass a trusted host within the verifier, never a network peer.
/// For a field supply its index and a presence method only when a separate
/// page holds the bit. A missing value proof selects the full directory.
/// The result or native refusal includes ten meter charges in resource order.
#[pyfunction]
#[pyo3(signature=(prefix, trusted, host, operation, position, *, read_limits, limits, index=None, proof=None, presence=None))]
#[expect(
    clippy::too_many_arguments,
    reason = "the binding separates the trusted pins, scope, read limits and proof methods"
)]
pub(crate) fn access_gts_state<'py>(
    py: Python<'py>,
    prefix: &Bound<'py, PyBytes>,
    trusted: &Bound<'py, PyAny>,
    host: &Bound<'py, PyAny>,
    operation: &str,
    position: u64,
    read_limits: &PyGtsReadLimits,
    limits: [u64; 10],
    index: Option<u64>,
    proof: Option<&Bound<'py, PyBytes>>,
    presence: Option<&Bound<'py, PyAny>>,
) -> PyResult<Bound<'py, PyDict>> {
    let mut meter = Meter::new(Charges { values: limits });
    let mut exception = None;
    let result = (|| {
        if trusted.is_none() {
            return Err(native_gts_error(Error::Untrusted));
        }
        let bytes = prefix.as_bytes();
        if bytes.len() > read_limits.inner.encoded_input_bytes {
            return Err(native_gts_error(GtsReadLimitError::input(
                bytes.len(),
                read_limits.inner,
            )));
        }
        let pins = Trusted::capture(
            |name| identifier(trusted, name),
            |name| trusted.get_item(name)?.extract(),
            || native_gts_error(Error::Invalid),
        )?;
        let presence = match presence {
            None => None,
            Some(item) if item.cast::<PyString>().is_ok_and(|s| s == "directory") => {
                Some(Membership::Directory)
            }
            Some(item) => Some(Membership::Compact(item.cast::<PyBytes>()?.as_bytes())),
        };
        let proof = proof.map(PyBytesMethods::as_bytes);
        if proof.is_some_and(|record| record.len() > MAX_PROOF_BYTES)
            || matches!(presence, Some(Membership::Compact(record)) if record.len() > MAX_PROOF_BYTES)
        {
            return Err(native_gts_error(Error::Invalid));
        }
        let query =
            Query::parse(operation, position, index, proof, presence).map_err(native_gts_error)?;
        pins.execute(
            bytes,
            authenticated_gts_read_limits_v1(read_limits.inner),
            query,
            &Host(host),
            &mut meter,
            &mut exception,
            |value| result_dict(py, value),
        )
        .map_err(native_gts_error)?
    })();
    charged(py, result, &meter, exception)
}

fn charged<'py>(
    py: Python<'py>,
    result: PyResult<Bound<'py, PyDict>>,
    meter: &Meter,
    exception: Option<PyErr>,
) -> PyResult<Bound<'py, PyDict>> {
    match result {
        Ok(out) => {
            out.set_item("charges", meter.charges().values)?;
            Ok(out)
        }
        Err(refusal) => {
            refusal
                .value(py)
                .setattr("charges", meter.charges().values)?;
            if let Some(cause) = exception {
                refusal.set_cause(py, Some(cause));
            }
            Err(refusal)
        }
    }
}

/// Check a signed receipt against the original request and frozen objects.
/// Supply independently obtained pins, grants, clock and witnesses. The
/// six judgments do not prove effect delivery or authorize a retry.
#[pyfunction]
#[pyo3(signature=(prefix,carrier,request,image,manifest,trusted,purpose,*,read_limits,limits,held_keys,trusted_keys))]
#[expect(
    clippy::too_many_arguments,
    clippy::needless_pass_by_value,
    reason = "PyO3 extracts the independent key sequences into owned rows that the verifier borrows"
)]
pub(crate) fn verify_gts_receipt<'py>(
    py: Python<'py>,
    prefix: &Bound<'py, PyBytes>,
    carrier: &Bound<'py, PyBytes>,
    request: &Bound<'py, PyBytes>,
    image: &Bound<'py, PyBytes>,
    manifest: &Bound<'py, PyBytes>,
    trusted: &Bound<'py, PyAny>,
    purpose: &str,
    read_limits: &PyGtsReadLimits,
    limits: [u64; 10],
    held_keys: Vec<HeldKeyRow>,
    trusted_keys: Vec<Vec<u8>>,
) -> PyResult<Bound<'py, PyDict>> {
    let mut meter = Meter::new(Charges { values: limits });
    let result = (|| {
        for input in [prefix, carrier] {
            if input.as_bytes().len() > read_limits.inner.encoded_input_bytes {
                return Err(native_gts_error(GtsReadLimitError::input(
                    input.as_bytes().len(),
                    read_limits.inner,
                )));
            }
        }
        if trusted.is_none() {
            return Err(native_gts_error(Error::Untrusted));
        }
        let integer = |name: &str| -> PyResult<_> {
            let value = trusted.get_item(name)?;
            if value.is_instance_of::<PyBool>() {
                return Err(PyTypeError::new_err("receipt numbers require integers"));
            }
            Ok(value)
        };
        let granted = trusted.get_item("grant")?.cast::<PyBool>()?.is_true();
        let grant_purpose = granted
            .then(|| trusted.get_item("grant_purpose")?.extract::<String>())
            .transpose()?;
        let scope = ReceiptScope::capture(
            purpose,
            grant_purpose.as_deref(),
            |name| identifier(trusted, name),
            |name| integer(name)?.extract(),
            |name| integer(name)?.extract(),
            |name| Ok(trusted.get_item(name)?.cast::<PyBool>()?.is_true()),
        )?;
        ReceiptEvidence::check_lengths(
            [prefix, carrier, request, image, manifest].map(|value| value.as_bytes().len()),
            &meter,
        )
        .map_err(native_gts_error)?;
        let keys = signature_inputs(&held_keys, &trusted_keys)?;
        let evidence = ReceiptEvidence {
            prefix: prefix.as_bytes(),
            carrier: carrier.as_bytes(),
            request: request.as_bytes(),
            image: image.as_bytes(),
            manifest: manifest.as_bytes(),
        };
        let report = scope
            .verify(
                evidence,
                authenticated_gts_read_limits_v1(read_limits.inner),
                &keys,
                &mut meter,
            )
            .map_err(native_gts_error)?;
        let out = PyDict::new(py);
        for (name, judgment) in report.judgments() {
            out.set_item(name, judgment)?;
        }
        Ok(out)
    })();
    charged(py, result, &meter, None)
}
