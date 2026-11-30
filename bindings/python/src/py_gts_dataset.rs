// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! `PyRdfDataset` — a Python handle to a frozen, immutable [`crate::RdfDataset`]
//! (C7 foundation).
//!
//! This pyclass wraps a `DatasetHandle` so a parsed RDF artifact can cross the
//! FFI boundary ONCE (as bytes), be frozen into the validated IR, and then be
//! consumed natively (count, GTS emission) WITHOUT re-serializing back to text.
//! A later commit (C7) migrates the text-exchange call sites onto this
//! handle so the producer/consumer seam stops round-tripping through N-Quads.
//!
//! Construction parses Turtle/N-Quads/TriG through the PyO3-free
//! [`crate::dataset_from_bytes`] helper so Python and Rust ingress share one
//! concrete-IR path.

use purrdf_core::DatasetHandle;
use purrdf_lex::allocation::{Memory, Resident};

use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PyString};

use crate::gts::{
    AuthenticatedGtsEvidenceV1, AuthenticatedGtsKeyAlgorithmV1, AuthenticatedGtsKeyV1,
    AuthenticatedGtsPolicyV1, AuthenticatedGtsSignaturePolicyV1, GtsDatasetReadError,
    authenticated_gts_read_limits_v1, authenticated_import_gts_v1, read_gts_dataset,
};
use crate::py_gts::rdf_format;
use crate::py_gts_view::PyGtsReadLimits;
use crate::py_jsonld::{PyCompiledJsonLdContext, options_from_inputs, serialize_frozen};
use crate::py_store::PyRdfFormat;
use crate::py_store::presentation::native_error;
use crate::{RdfLookaside, canonical_flat_nquads, gts_write};

/// A Python handle to a frozen [`crate::RdfDataset`].
#[pyclass(name = "RdfDataset", frozen)]
#[derive(Debug)]
pub struct PyRdfDataset {
    inner: DatasetHandle,
}

/// One caller-pinned GTS public key.
#[pyclass(name = "GtsTrustedKeyV1", frozen)]
#[derive(Debug)]
pub struct PyGtsTrustedKeyV1 {
    inner: AuthenticatedGtsKeyV1,
}

#[pymethods]
impl PyGtsTrustedKeyV1 {
    #[new]
    fn new(py: Python<'_>, key_id: &[u8], algorithm: &str, public_key: &[u8]) -> PyResult<Self> {
        let algorithm = match algorithm {
            "ed25519" => AuthenticatedGtsKeyAlgorithmV1::Ed25519,
            "composite" => AuthenticatedGtsKeyAlgorithmV1::Composite,
            _ => {
                return Err(PyValueError::new_err(
                    "algorithm must be 'ed25519' or 'composite'",
                ));
            }
        };
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        Ok(Self {
            inner: copy_authenticated_key(key_id, algorithm, public_key, &mut memory)
                .map_err(|diagnostic| native_error(py, &diagnostic))?,
        })
    }
}

/// Evidence returned with an authenticated GTS dataset.
#[pyclass(name = "GtsAuthenticationEvidenceV1", frozen)]
#[derive(Clone, Debug)]
pub struct PyGtsAuthenticationEvidenceV1 {
    inner: AuthenticatedGtsEvidenceV1,
}

#[pymethods]
impl PyGtsAuthenticationEvidenceV1 {
    #[getter]
    fn generation(&self) -> &'static str {
        self.inner.generation().label()
    }

    #[getter]
    fn observed_head<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyBytes>> {
        PyBytes::new_with(py, self.inner.observed_head().len(), |output| {
            output.copy_from_slice(self.inner.observed_head());
            Ok(())
        })
    }

    #[getter]
    const fn signatures(&self) -> usize {
        self.inner.signatures()
    }

    #[getter]
    const fn authenticated_segments(&self) -> usize {
        self.inner.authenticated_segments()
    }

    #[getter]
    const fn trusted_keys_supplied(&self) -> usize {
        self.inner.trusted_keys_supplied()
    }
}

purrdf_lex::constructors! {
    impl PyRdfDataset {
        /// Wrap an already-validated native dataset without reparsing bytes.
        pub(crate) fn from_frozen(inner: impl Into<DatasetHandle>) -> Self { .. };
    }
}

impl PyRdfDataset {
    /// An owned handle on the frozen dataset.
    ///
    /// A storage-owner clone rather than a borrow so callers (the entailment surface in
    /// [`crate::py_entail`]) can carry the dataset across a `Python::detach`
    /// boundary without holding a reference to this Python-owned object while the
    /// GIL is released.
    pub(crate) fn dataset(&self) -> DatasetHandle {
        self.inner.clone()
    }
}

#[pymethods]
impl PyRdfDataset {
    /// Build a frozen dataset by parsing RDF `data` (bytes or str) in `format`.
    ///
    /// `base` is the document base relative IRI references resolve against — the same
    /// parameter the module-level `parse` and `Store.load` carry. Omitted means "no
    /// base in scope", so a relative reference hard-fails with `iri-relative-no-base`
    /// rather than resolving against a base invented here; an in-document base still
    /// wins over this one.
    #[new]
    #[pyo3(signature = (data, format, *, base=None))]
    fn new(
        py: Python<'_>,
        data: &Bound<'_, PyAny>,
        format: PyRdfFormat,
        base: Option<String>,
    ) -> PyResult<Self> {
        let bytes = read_bytes(data)?;
        let inner = py
            .detach(move || {
                crate::parse_dataset(&bytes, rdf_format(format).media_type(), base.as_deref())
                    .map_err(|e| format!("parse error: {e}"))
            })
            .map_err(PyValueError::new_err)?;
        Ok(Self {
            inner: inner.into(),
        })
    }

    /// Load a complete RDF dataset without authenticating its signer.
    ///
    /// This is the unauthenticated compatibility import. Use
    /// `from_gts_authenticated_v1` for caller-pinned trust.
    #[staticmethod]
    fn from_gts(py: Python<'_>, data: &[u8]) -> PyResult<Self> {
        let dataset = py
            .detach(|| read_gts_dataset(data))
            .map_err(|error| match error {
                GtsDatasetReadError::Legacy(diagnostic)
                | GtsDatasetReadError::GenerationTwo(diagnostic) => native_error(py, &diagnostic),
                error => PyValueError::new_err(error.to_string()),
            })?;
        Ok(Self::from_frozen(dataset))
    }

    /// Authenticate a GTS v1 or v2 container before publishing its dataset.
    #[staticmethod]
    #[pyo3(signature = (data, trusted_keys, *, signature_policy, expected_head, read_limits))]
    #[allow(clippy::needless_pass_by_value)] // binding ABI receives the Python list by value
    fn from_gts_authenticated_v1(
        py: Python<'_>,
        data: &[u8],
        trusted_keys: Vec<PyRef<'_, PyGtsTrustedKeyV1>>,
        signature_policy: &str,
        expected_head: &[u8],
        read_limits: PyRef<'_, PyGtsReadLimits>,
    ) -> PyResult<(Self, PyGtsAuthenticationEvidenceV1)> {
        let signature_policy = match signature_policy {
            "v1-all-trusted" => AuthenticatedGtsSignaturePolicyV1::RequireAllTrusted,
            _ => {
                return Err(PyValueError::new_err(
                    "signature_policy must be 'v1-all-trusted'",
                ));
            }
        };
        let limits = authenticated_gts_read_limits_v1(read_limits.inner);
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        let keys = memory
            .try_map(trusted_keys.iter(), |key, memory| {
                copy_authenticated_key(
                    key.inner.key_id(),
                    key.inner.algorithm(),
                    key.inner.public_key(),
                    memory,
                )
            })
            .map_err(|diagnostic| native_error(py, &diagnostic))?;
        let expected_head = expected_head
            .try_into()
            .map_err(|_| PyValueError::new_err("expected_head must contain exactly 32 bytes"))?;
        let policy = AuthenticatedGtsPolicyV1::new(keys, expected_head, signature_policy, limits)
            .map_err(|diagnostic| native_error(py, &diagnostic))?;
        let imported = py
            .detach(|| authenticated_import_gts_v1(data, &policy))
            .map_err(|diagnostic| native_error(py, &diagnostic))?;
        let (dataset, evidence) = imported.into_parts();
        Ok((
            Self::from_frozen(dataset),
            PyGtsAuthenticationEvidenceV1 { inner: evidence },
        ))
    }

    /// The number of deduplicated quads.
    fn quad_count(&self) -> usize {
        self.inner.quad_count()
    }

    /// The number of distinct interned terms.
    fn term_count(&self) -> usize {
        self.inner.term_count()
    }

    /// Canonical native columnar rows, including declared empty named graphs.
    fn columnar_rows<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let projection = py
            .detach(|| {
                purrdf_columnar::project(self.inner.as_ref(), &purrdf_core::ContentStore::new())
            })
            .map_err(|error| PyValueError::new_err(error.to_string()))?;
        crate::py_gts_view::columnar_rows_dict(py, &projection)
    }

    /// Native Parquet file bytes; callers choose where to write these files.
    fn to_parquet_files<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let encoded = py
            .detach(|| {
                purrdf_columnar::write(
                    self.inner.as_ref(),
                    &purrdf_core::ContentStore::new(),
                    purrdf_columnar::Compression::Uncompressed,
                )
            })
            .map_err(|error| PyValueError::new_err(error.to_string()))?;
        crate::py_gts_view::columnar_parquet_dict(py, &encoded.files)
    }

    fn __len__(&self) -> usize {
        self.inner.quad_count()
    }

    /// Serialize this immutable dataset to the canonical line sequence of the
    /// nested-refinement labelling, spelled as N-Quads 1.2 with decimal blank-node
    /// labels.
    ///
    /// The readable surface of a frozen dataset: without it a handle returned by
    /// `purrdf.entail.materialize` can be counted but never inspected. The output
    /// is the same serializer the shared string boundary uses, so a closure
    /// obtained through the dataset path and the same closure obtained through
    /// `purrdf.entail.materialize_nt` are byte-identical.
    ///
    /// N-Quads, and named `to_nquads` for that reason. N-Triples is a syntactic
    /// subset, so a dataset whose quads all sit in the default graph serializes
    /// to a valid N-Triples document — but a dataset that names graphs keeps the
    /// graph term rather than silently dropping it, which is exactly the case a
    /// `to_ntriples` spelling would misdescribe. There is deliberately no alias:
    /// one serializer, one name.
    ///
    /// This handle can wrap arbitrary caller-supplied bytes, so a refusal (the
    /// labelling's typed `input`, `graph`, `width` or `limit` refusal) is raised as an
    /// ordinary `ValueError` via the typed [`canonical_flat_nquads`] path, never a
    /// process abort.
    #[pyo3(signature = (*, canonical_search, cancel=None))]
    fn to_nquads(
        &self,
        py: Python<'_>,
        canonical_search: &str,
        cancel: Option<&crate::py_store::PyCancellationToken>,
    ) -> PyResult<crate::py_canonical::PyCanonicalResult> {
        let (text, receipts) = crate::py_canonical::run(py, canonical_search, cancel, |control| {
            canonical_flat_nquads(self.inner.as_ref(), control)
        })?;
        crate::py_canonical::finish(py, text.nquads(), receipts)
    }

    /// Serialize this immutable dataset as configured JSON-LD or YAML-LD.
    #[pyo3(signature = (output_format, *, options_json=None, context=None, yaml_schema_url=None))]
    fn serialize_jsonld(
        &self,
        py: Python<'_>,
        output_format: &str,
        options_json: Option<&str>,
        context: Option<&PyCompiledJsonLdContext>,
        yaml_schema_url: Option<&str>,
    ) -> PyResult<String> {
        let options = options_from_inputs(options_json, context, yaml_schema_url)?;
        py.detach(|| serialize_frozen(&self.inner, output_format, &options))
    }

    /// Emit a GTS byte stream for this dataset under `profile`. Uses the
    /// [`gts_write`] encoder (separate `terms`/`quads`/`reifies`/`annot` frames via
    /// `Writer::deterministic`); the folded graph is semantically identical to the
    /// snapshot-frame producer (the SEMANTIC-FOLD gate, STEP 1).
    #[pyo3(signature = (profile="dist"))]
    fn to_gts(&self, py: Python<'_>, profile: &str) -> PyResult<Py<PyBytes>> {
        // A bare dataset carries no out-of-band envelope, so the lookaside is empty
        // (matching the prior compat-bridge behavior, which yielded an empty lookaside).
        let dataset = &self.inner;
        let bytes = py
            .detach(|| gts_write::to_gts(dataset.as_ref(), &RdfLookaside::default(), profile))
            .map_err(|e| PyValueError::new_err(e.to_string()))?;
        Ok(PyBytes::new(py, &bytes).unbind())
    }

    /// Encode one committed GTS v2 segment in arrival order.
    fn to_gts_v2(&self, py: Python<'_>) -> PyResult<Py<PyBytes>> {
        let bytes = py
            .detach(|| gts_write::to_gts_v2(self.inner.as_ref()))
            .map_err(|diagnostic| native_error(py, &diagnostic))?;
        let result = PyBytes::new_with(py, bytes.len(), |output| {
            output.copy_from_slice(&bytes);
            Ok(())
        })?;
        Ok(result.unbind())
    }
}

fn copy_authenticated_key<S: purrdf_lex::allocation::Admission + ?Sized>(
    key_id: &[u8],
    algorithm: AuthenticatedGtsKeyAlgorithmV1,
    public_key: &[u8],
    memory: &mut Memory<'_, S>,
) -> Result<AuthenticatedGtsKeyV1, purrdf_core::RdfDiagnostic> {
    Ok(AuthenticatedGtsKeyV1::new(
        memory.collect(key_id.iter().copied())?,
        algorithm,
        memory.collect(public_key.iter().copied())?,
    ))
}

fn read_bytes(data: &Bound<'_, PyAny>) -> PyResult<Vec<u8>> {
    if let Ok(bytes) = data.cast::<PyBytes>() {
        return Ok(bytes.as_bytes().to_vec());
    }
    if let Ok(text) = data.cast::<PyString>() {
        return Ok(text.to_str()?.as_bytes().to_vec());
    }
    Err(PyValueError::new_err("data must be bytes or str"))
}

// PyRdfDataset is registered via `py_gts::register`; no standalone `register` here
// beyond the class add, which `register` performs.
pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyRdfDataset>()?;
    m.add_class::<PyGtsTrustedKeyV1>()?;
    m.add_class::<PyGtsAuthenticationEvidenceV1>()?;
    Ok(())
}
