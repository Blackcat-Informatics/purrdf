// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use crate::py_store::{GovernorArgs, PyCancellationToken, run_governed};
use purrdf_validate::shard_query::{ShardInputs, ShardPlan, ShardQueries};
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PySequence};

use crate::py_gts_summary::digest;
use crate::py_gts_view::PyGtsReadLimits;
use crate::py_store::presentation::native_error;

type File<'py> = (
    Bound<'py, PyBytes>,
    Bound<'py, PyBytes>,
    Bound<'py, PyBytes>,
    Bound<'py, PyBytes>,
);

/// A certified public GTS shard set with a fresh account for every query.
#[pyclass(name = "GtsShardSet")]
pub(crate) struct PyGtsShardSet(ShardQueries);

#[pymethods]
impl PyGtsShardSet {
    /// Pass (publication pin, state pin, publication bytes, source bytes)
    /// for the set and each member. Each identifier is 32 bytes.
    #[new]
    fn new<'py>(
        py: Python<'py>,
        history: &[u8],
        projection: &str,
        set: File<'py>,
        members: &Bound<'py, PySequence>,
        pages: &Bound<'py, PySequence>,
        read_limits: &PyGtsReadLimits,
    ) -> PyResult<Self> {
        let history = digest(history, "history")?;
        let mut words = [0_u64; 16];
        let count = pages.len()?;
        let group = words.get_mut(..count).ok_or_else(|| {
            PyValueError::new_err("GTS shard sets accept at most four page families")
        })?;
        for (index, value) in group.iter_mut().enumerate() {
            *value = pages.get_item(index)?.extract()?;
        }
        let mut inputs = ShardInputs::new(read_limits.inner);
        let mut add = |(publication, state, bytes, source): File<'py>| {
            let mut file = inputs
                .allocate(
                    digest(publication.as_bytes(), "publication")?,
                    digest(state.as_bytes(), "state")?,
                    bytes.as_bytes().len(),
                    source.as_bytes().len(),
                )
                .map_err(|e| native_error(py, &e))?;
            file.bytes.copy_from_slice(bytes.as_bytes());
            file.source.copy_from_slice(source.as_bytes());
            inputs.add(file).map_err(|e| native_error(py, &e))
        };
        add(set)?;
        for index in 0..members.len()? {
            add(members.get_item(index)?.extract()?)?;
        }
        py.detach(move || inputs.certify(history, projection, &words[..count]))
            .map(Self)
            .map_err(|e| native_error(py, &e))
    }

    /// Export the strict public reconstruction for independent authentication.
    fn receipt<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyBytes>> {
        let bytes = py
            .detach(|| self.0.receipt())
            .map_err(|e| native_error(py, &e))?;
        PyBytes::new_with(py, bytes.len(), |target| {
            target.copy_from_slice(&bytes);
            Ok(())
        })
    }

    /// Authenticate the set and receipt using a trusted JSON approval.
    #[staticmethod]
    fn reopen(
        py: Python<'_>,
        set: &[u8],
        receipt: &[u8],
        approval: &[u8],
        read_limits: &PyGtsReadLimits,
    ) -> PyResult<Self> {
        let limits = read_limits.inner;
        py.detach(|| {
            let mut bytes = Vec::new();
            if set.len() <= limits.encoded_input_bytes {
                purrdf_lex::allocation::Memory::new(&mut purrdf_lex::allocation::Resident)
                    .reserve(&mut bytes, set.len())?;
                bytes.extend_from_slice(set);
            } else {
                return Err(purrdf_validate::native_error::diagnostic(
                    "gts-shard-operation",
                    purrdf_gts::reader::GtsReadLimitError::input(set.len(), limits),
                    None,
                ));
            }
            ShardQueries::reopen(bytes, receipt, approval, limits)
        })
        .map(Self)
        .map_err(|e| native_error(py, &e))
    }

    /// Release all retained states of a member publication for this handle.
    /// Return false if it is unknown or already released.
    fn release_member(&mut self, publication: &[u8]) -> PyResult<bool> {
        Ok(self.0.release_member(&digest(publication, "publication")?))
    }

    /// Return rank witnesses, undecided correlations and scan evidence.
    #[pyo3(signature = (query, workspace, mode="core", *, read=None))]
    fn query_evidence<'py>(
        &self,
        py: Python<'py>,
        query: &str,
        workspace: u64,
        mode: &str,
        read: Option<Py<PyAny>>,
    ) -> PyResult<Bound<'py, PyDict>> {
        let plan = py
            .detach(|| ShardPlan::prepare(query))
            .map_err(|e| native_error(py, &e))?;
        let answer = if let Some(read) = read {
            py.detach(|| {
                self.0.query_evidence_ranges(
                    &plan,
                    mode,
                    workspace,
                    |pin, start, target| {
                        Python::attach(|py| {
                            let pin = PyBytes::new_with(py, pin.len(), |bytes| {
                                bytes.copy_from_slice(pin);
                                Ok(())
                            })?;
                            let data = read.bind(py).call1((pin, start, target.len()))?;
                            if data.is_none() {
                                return Ok(None);
                            }
                            let bytes = data.cast::<PyBytes>()?.as_bytes();
                            if bytes.len() == target.len() {
                                target.copy_from_slice(bytes);
                            }
                            Ok(Some(bytes.len()))
                        })
                    },
                    |e, cause| {
                        Python::attach(|py| {
                            let error = native_error(py, &e);
                            if cause.is_some() {
                                error.set_cause(py, cause);
                            }
                            error
                        })
                    },
                )
            })?
        } else {
            py.detach(|| self.0.query_evidence(&plan, mode, workspace))
                .map_err(|e| native_error(py, &e))?
        };
        crate::py_native_fields::inspect(py, &answer)
    }

    /// Govern strict SPARQL and return the answer bound and paired receipts.
    #[pyo3(signature = (query, mode, workspace, *, fuel=None, deadline_ms=None, max_answers=None,
        max_intermediate_cells=None, max_scratch_bytes=None, max_remote_requests=None,
        max_live_bytes=None, max_udf_depth=None, unlimited_udf_depth=false, no_ceiling=false, cancel=None))]
    #[allow(
        clippy::too_many_arguments,
        reason = "Python names each governor as a keyword argument"
    )]
    fn query_governed<'py>(
        &self,
        py: Python<'py>,
        query: &str,
        mode: &str,
        workspace: u64,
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
        let answer = run_governed(py, args, cancel, |governors| {
            Ok(self.0.query_governed(query, mode, workspace, governors))
        })?
        .map_err(|e| native_error(py, &e))?;
        crate::py_native_fields::inspect(py, &answer)
    }

    /// Return the complete result and its query evidence as native records.
    fn query<'py>(
        &self,
        py: Python<'py>,
        query: &str,
        mode: &str,
        workspace: u64,
    ) -> PyResult<Bound<'py, PyDict>> {
        let answer = py
            .detach(|| self.0.query(query, mode, workspace))
            .map_err(|e| native_error(py, &e))?;
        crate::py_native_fields::inspect(py, &answer)
    }
}
