// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use purrdf::RdfTextDirection;
use purrdf::gts::authenticated_gts_read_limits_v1;
use purrdf_gts::reader::GtsReadLimitError;
use purrdf_gts::v2::{
    AdjacencySourceProbe as Edge, Binding, BindingSourceProbe, DictionarySourceProbe as Dictionary,
    LiteralDirection, Referent, SourceIndexRequest, SourceQueryTerms, SourceSelection,
    SourceSelectionProbe, SourceTermProbe as Test, StatementQuery, StatementQueryRead,
    StatementSourceProbe, Suppression, TripleComponent, TypedValue, select_source_index,
};
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PyList, PyString, PyTuple};

use crate::py_gts::native_gts_error;
use crate::py_gts_summary::{HeldKeyRow, digest, signature_inputs};
use crate::py_gts_view::PyGtsReadLimits;

/// Exact external terms for source queries. Text inputs are UTF-8 bytes.
#[pyclass(name = "GtsSourceTerms")]
pub(crate) struct PyGtsSourceTerms(pub(crate) SourceQueryTerms);

#[pymethods]
impl PyGtsSourceTerms {
    #[new]
    fn new(read_limits: &PyGtsReadLimits) -> Self {
        Self(SourceQueryTerms::new(read_limits.inner))
    }

    fn add_iri(&mut self, utf8: &Bound<'_, PyBytes>) -> PyResult<u64> {
        self.0.add_iri(utf8.as_bytes()).map_err(native_gts_error)
    }

    fn add_blank(&mut self, segment: u64, label: &Bound<'_, PyBytes>) -> PyResult<u64> {
        self.0
            .add_blank(segment, label.as_bytes())
            .map_err(native_gts_error)
    }

    fn add_typed(&mut self, lexical: &Bound<'_, PyBytes>, datatype: u64) -> PyResult<u64> {
        self.0
            .add_typed(lexical.as_bytes(), datatype)
            .map_err(native_gts_error)
    }

    #[pyo3(signature = (lexical, language, direction = None))]
    fn add_language(
        &mut self,
        lexical: &Bound<'_, PyBytes>,
        language: &Bound<'_, PyBytes>,
        direction: Option<&str>,
    ) -> PyResult<u64> {
        let direction = direction
            .map(|token| match RdfTextDirection::from_str_token(token) {
                Some(RdfTextDirection::Ltr) => Ok(LiteralDirection::LeftToRight),
                Some(RdfTextDirection::Rtl) => Ok(LiteralDirection::RightToLeft),
                None => Err(PyValueError::new_err("direction must be 'ltr' or 'rtl'")),
            })
            .transpose()?;
        self.0
            .add_language(lexical.as_bytes(), language.as_bytes(), direction)
            .map_err(native_gts_error)
    }

    fn add_triple(&mut self, subject: u64, predicate: u64, object: u64) -> PyResult<u64> {
        self.0
            .add_triple([subject, predicate, object])
            .map_err(native_gts_error)
    }
}

pub(crate) enum Endpoint<'py> {
    Scalar(TypedValue<'static>),
    Octets(Bound<'py, PyBytes>),
}

impl<'py> Endpoint<'py> {
    pub(crate) fn parse(value: &Bound<'py, PyAny>) -> PyResult<Self> {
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

    pub(crate) fn value(&self) -> TypedValue<'_> {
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
    Terms(PyRef<'py, PyGtsSourceTerms>, Test<u64>),
}

fn referent(kind: &str, id: [u8; 32]) -> PyResult<Referent> {
    match kind {
        "blob" => Ok(Referent::Blob(id)),
        "frame" => Ok(Referent::Frame(id)),
        "state" => Ok(Referent::State(id)),
        _ => Err(PyValueError::new_err(
            "a referent must be a blob, frame or state",
        )),
    }
}

fn suppression<'py>(kind: &str, test: &Bound<'py, PyTuple>) -> PyResult<Probe<'py>> {
    let (terms, suppression) = match kind {
        "hide-term" | "hide-graph" | "hide-reifier" => {
            let (_, terms, term): (Bound<'py, PyString>, _, _) = test.extract()?;
            (
                terms,
                match kind {
                    "hide-term" => Suppression::Term(term),
                    "hide-graph" => Suppression::Graph(term),
                    _ => Suppression::Reifier(term),
                },
            )
        }
        "hide-quad" | "hide-annotation" => {
            let (_, terms, s, p, o, graph): (Bound<'py, PyString>, _, _, _, _, _) =
                test.extract()?;
            (
                terms,
                if kind == "hide-quad" {
                    Suppression::Quad([s, p, o], graph)
                } else {
                    Suppression::Annotation([s, p, o], graph)
                },
            )
        }
        "hide-reifier-binding" => {
            let (_, terms, r, t, graph): (Bound<'py, PyString>, _, _, _, _) = test.extract()?;
            (terms, Suppression::ReifierBinding([r, t], graph))
        }
        "hide-blob" => {
            let (_, terms, identifier): (Bound<'py, PyString>, _, Bound<'py, PyBytes>) =
                test.extract()?;
            (
                terms,
                Suppression::Blob(digest(identifier.as_bytes(), "a blob identifier")?),
            )
        }
        "hide-binding" => {
            let (_, terms, term, target, identifier): (
                Bound<'py, PyString>,
                _,
                _,
                Bound<'py, PyString>,
                Bound<'py, PyBytes>,
            ) = test.extract()?;
            let referent = referent(
                target.to_str()?,
                digest(identifier.as_bytes(), "a binding identifier")?,
            )?;
            (terms, Suppression::Binding(Binding { term, referent }))
        }
        _ => {
            return Err(PyValueError::new_err(format!(
                "unknown suppression test {kind:?}"
            )));
        }
    };
    Ok(Probe::Terms(terms, Test::Suppression(suppression)))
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
                if kind == "declaration" {
                    Self::Declaration(id)
                } else {
                    Self::Referent(referent(kind, id)?)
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
            name if name.starts_with("hide-") => return suppression(name, test),
            "outgoing" | "incoming" => {
                let (_, terms, predicate, endpoint, graph): (Bound<'py, PyString>, _, _, _, _) =
                    test.extract()?;
                let edge = if kind == "outgoing" {
                    Edge::Outgoing {
                        graph,
                        predicate,
                        subject: endpoint,
                    }
                } else {
                    Edge::Incoming {
                        graph,
                        predicate,
                        object: endpoint,
                    }
                };
                Self::Terms(terms, Test::Adjacency(edge))
            }
            "predicate" => {
                let (_, terms, predicate, graph): (Bound<'py, PyString>, _, _, _) =
                    test.extract()?;
                Self::Terms(terms, Test::Adjacency(Edge::Predicate { graph, predicate }))
            }
            "binding-term" | "empty-graph" | "definition" => {
                let (_, terms, term): (Bound<'py, PyString>, _, _) = test.extract()?;
                Self::Terms(
                    terms,
                    match kind {
                        "binding-term" => Test::Binding(term),
                        "empty-graph" => Test::Adjacency(Edge::EmptyGraph(term)),
                        _ => Test::Dictionary(Dictionary::Definition(term)),
                    },
                )
            }
            "statement-reifier" => {
                let (_, terms, reifier, graph): (Bound<'py, PyString>, _, _, _) = test.extract()?;
                Self::Terms(
                    terms,
                    Test::Statement(StatementSourceProbe::Reifier { reifier, graph }),
                )
            }
            "statement-component" | "parent-component" | "ancestors" => {
                let (_, terms, slot, term): (Bound<'py, PyString>, _, _, _) = test.extract()?;
                let slot = TripleComponent::from_slot(slot)
                    .ok_or_else(|| PyValueError::new_err("component slot must be 0, 1 or 2"))?;
                Self::Terms(
                    terms,
                    match kind {
                        "parent-component" => {
                            Test::Dictionary(Dictionary::ParentComponent { slot, term })
                        }
                        "ancestors" => Test::DictionaryAncestors(slot, term),
                        _ => Test::Statement(StatementSourceProbe::Component { slot, term }),
                    },
                )
            }
            "statement-target" | "annotation-predicate" | "annotation-object" => {
                let (_, terms, term): (Bound<'py, PyString>, _, _) = test.extract()?;
                let probe = match kind {
                    "statement-target" => StatementSourceProbe::Target(term),
                    "annotation-predicate" => StatementSourceProbe::AnnotationPredicate(term),
                    _ => StatementSourceProbe::AnnotationObject(term),
                };
                Self::Terms(terms, Test::Statement(probe))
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
            Self::Terms(terms, probe) => {
                return Ok(match probe.resolve(&terms.0) {
                    Ok(probe) => probe.bind(&terms.0),
                    Err(error) => SourceSelectionProbe::Unbound(error.family),
                });
            }
        };
        Ok(SourceSelectionProbe::Binding(binding))
    }
}

fn result_dict(py: Python<'_>, result: SourceSelection) -> PyResult<Bound<'_, PyDict>> {
    let out = PyDict::new(py);
    if let Some(finding) = result.finding() {
        out.set_item("finding", finding)?;
    }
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
/// are 32 bytes. Use `("binding-term", terms, handle)` for any exact term.
/// Statement, suppression, adjacency and dictionary tests
/// take a `GtsSourceTerms` arena followed by their operands. Supply
/// `None` for the default graph. Component slots are 0 for subject, 1 for
/// predicate and 2 for object. The caller authenticates the audience and
/// verifies surviving records. Missing evidence or an exceeded probe limit
/// returns a full scan.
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

/// Select exact statements in a generation two source.
///
/// Absent handles are wildcards. A supplied annotation field requires an
/// annotation that matches on the resolved reifier. By default suppressed
/// rows cannot qualify either side of the join. The result gives examined
/// rows and selected occurrences in physical order. Each occurrence is
/// `(segment, position, ordinal, annotation_count, hidden, sealed)` with a
/// count of `None` for a binding. The host requires a complete clear
/// generation two source. Unopened sealed content raises a native read
/// error. A generation one input returns `None`.
#[pyfunction]
#[pyo3(signature = (data, audience, terms, components, *, annotation_predicate=None, annotation_object=None, include_hidden=false, read_limits, payload_limit, location_limit, held_keys=Vec::new(), trusted_keys=Vec::new()))]
#[expect(
    clippy::needless_pass_by_value,
    clippy::too_many_arguments,
    clippy::result_large_err,
    reason = "PyO3 extracts the typed query and preserves native read failures"
)]
pub(crate) fn select_gts_statements<'py>(
    py: Python<'py>,
    data: &Bound<'py, PyBytes>,
    audience: &Bound<'py, PyBytes>,
    terms: PyRef<'_, PyGtsSourceTerms>,
    components: (Option<u64>, Option<u64>, Option<u64>),
    annotation_predicate: Option<u64>,
    annotation_object: Option<u64>,
    include_hidden: bool,
    read_limits: PyRef<'_, PyGtsReadLimits>,
    payload_limit: u64,
    location_limit: u64,
    held_keys: Vec<HeldKeyRow>,
    trusted_keys: Vec<Vec<u8>>,
) -> PyResult<Option<Bound<'py, PyDict>>> {
    let (data, audience, limits) = (data.as_bytes(), audience.as_bytes(), read_limits.inner);
    if data.len() > limits.encoded_input_bytes {
        return Err(native_gts_error(GtsReadLimitError::input(
            data.len(),
            limits,
        )));
    }
    let pattern = terms
        .0
        .statement_pattern(components.into(), [annotation_predicate, annotation_object])
        .map_err(native_gts_error)?;
    let query = StatementQuery {
        operands: terms.0.fold(),
        pattern,
        include_hidden,
        payload_limit,
        location_limit,
    };
    let signatures = signature_inputs(&held_keys, &trusted_keys)?;
    let selected = py
        .detach(|| -> Result<_, purrdf_gts::v2::ReadError> {
            let Some(source) = StatementQueryRead::read(
                data,
                authenticated_gts_read_limits_v1(limits),
                &signatures,
                None,
                audience,
            )?
            else {
                return Ok(None);
            };
            let matches = source.select(query)?;
            Ok(Some((matches.examined_rows(), matches.into_rows())))
        })
        .map_err(native_gts_error)?;
    let Some((examined, rows)) = selected else {
        return Ok(None);
    };
    if rows.len() > limits.rows {
        return Err(native_gts_error(GtsReadLimitError::rows(
            rows.len(),
            limits,
        )));
    }
    let out = PyDict::new(py);
    out.set_item("examined_rows", examined)?;
    out.set_item(
        "rows",
        PyList::new(
            py,
            rows.into_iter().map(|row| {
                let [position, ordinal] = row.location;
                (
                    row.segment,
                    position,
                    ordinal,
                    row.annotation_count(),
                    row.hidden,
                    row.sealed,
                )
            }),
        )?,
    )?;
    Ok(Some(out))
}
