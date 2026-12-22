// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use purrdf_validate::shard_query::{ShardInputs, ShardQueries};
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
#[pyclass(name = "GtsShardSet", frozen)]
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
