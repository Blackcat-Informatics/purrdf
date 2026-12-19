// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Selection of the frames a GTS segment summary covers (`select_gts_summaries`).
//!
//! The function adapts its arguments to `purrdf_gts::v2::select_summaries` and
//! its plans to dictionaries. It adds no semantics: every refusal that is a
//! full scan in the engine is a full-scan plan here.

use pyo3::exceptions::{PyOverflowError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict};

use purrdf_gts::v2::{
    HeldKey, ReadCapacity, SignatureInputs, SummaryBound, SummarySelection, SummaryTest, TermKey,
    TermKeyForm, select_summaries,
};

use crate::py_gts::native_gts_error;

pub(crate) fn digest(bytes: &[u8], what: &str) -> PyResult<[u8; 32]> {
    <[u8; 32]>::try_from(bytes)
        .map_err(|_| PyValueError::new_err(format!("{what} must be 32 bytes")))
}

pub(crate) type HeldKeyRow = (Vec<u8>, u64, Vec<u8>);

pub(crate) fn signature_inputs<'a>(
    held_keys: &'a [HeldKeyRow],
    trusted_keys: &[Vec<u8>],
) -> PyResult<SignatureInputs<'a>> {
    let mut held = Vec::new();
    held.try_reserve_exact(held_keys.len())
        .map_err(native_gts_error)?;
    for (key_id, algorithm, public_key) in held_keys {
        held.push(HeldKey {
            key_id: digest(key_id, "a held key identifier")?,
            algorithm: *algorithm,
            public_key,
        });
    }
    let mut trusted = Vec::new();
    trusted
        .try_reserve_exact(trusted_keys.len())
        .map_err(native_gts_error)?;
    for key in trusted_keys {
        trusted.push(digest(key, "a trusted key identifier")?);
    }
    SignatureInputs::try_new(trusted, held).map_err(native_gts_error)
}

/// A test the caller states, owning the text and bytes a borrowed
/// [`SummaryTest`] needs.
enum Spec {
    FullScan,
    Range {
        predicate: String,
        low: SummaryBound,
        high: SummaryBound,
    },
    Iri(String),
    Literal {
        lexical: String,
        form: TermKeyForm,
        annotation: String,
    },
    Triple([[u8; 32]; 3]),
    Blank {
        segment: u64,
        label: Vec<u8>,
    },
}

impl Spec {
    fn test(&self) -> SummaryTest<'_> {
        match self {
            Self::FullScan => SummaryTest::FullScan,
            Self::Range {
                predicate,
                low,
                high,
            } => SummaryTest::Range {
                predicate,
                low: *low,
                high: *high,
            },
            Self::Iri(text) => SummaryTest::Term(TermKey::Iri(text)),
            Self::Literal {
                lexical,
                form,
                annotation,
            } => SummaryTest::Term(TermKey::Literal {
                lexical,
                form: *form,
                annotation,
            }),
            Self::Triple(parts) => SummaryTest::Term(TermKey::Triple(*parts)),
            Self::Blank { segment, label } => SummaryTest::Blank {
                segment: *segment,
                label,
            },
        }
    }
}

fn representable<T>(py: Python<'_>, result: PyResult<T>) -> PyResult<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.is_instance_of::<PyOverflowError>(py) => Ok(None),
        Err(error) => Err(error),
    }
}

fn bound(kind: &str, value: &Bound<'_, PyAny>) -> PyResult<Option<SummaryBound>> {
    let bound = match kind {
        "boolean" => value.extract().map(SummaryBound::Boolean),
        "unsigned" => value.extract().map(SummaryBound::Unsigned),
        "integer" => value.extract().map(SummaryBound::Integer),
        "time" => value
            .extract()
            .map(|(seconds, nanoseconds)| SummaryBound::Time {
                seconds,
                nanoseconds,
            }),
        _ => return Ok(None),
    };
    representable(value.py(), bound)
}

fn spec(test: &Bound<'_, PyAny>) -> PyResult<Spec> {
    let (head, rest): (String, Vec<Bound<'_, PyAny>>) = {
        let items: Vec<Bound<'_, PyAny>> = test.extract()?;
        let mut items = items.into_iter();
        let head = items
            .next()
            .ok_or_else(|| PyValueError::new_err("a summary test is not empty"))?
            .extract()?;
        (head, items.collect())
    };
    let arity = |count: usize| {
        if rest.len() == count {
            Ok(())
        } else {
            Err(PyValueError::new_err(format!(
                "a {head:?} test has {count} fields after its name"
            )))
        }
    };
    Ok(match head.as_str() {
        "range" => {
            arity(4)?;
            let predicate = rest[0].extract()?;
            let kind: String = rest[1].extract()?;
            let (Some(low), Some(high)) = (bound(&kind, &rest[2])?, bound(&kind, &rest[3])?) else {
                return Ok(Spec::FullScan);
            };
            Spec::Range {
                predicate,
                low,
                high,
            }
        }
        "iri" => {
            arity(1)?;
            Spec::Iri(rest[0].extract()?)
        }
        "literal" => {
            arity(3)?;
            let lexical = rest[0].extract()?;
            let form: String = rest[1].extract()?;
            let annotation = rest[2].extract()?;
            Spec::Literal {
                lexical,
                form: match form.as_str() {
                    "typed" => TermKeyForm::Typed,
                    "language" => TermKeyForm::Language,
                    "language-ltr" => TermKeyForm::LanguageLtr,
                    "language-rtl" => TermKeyForm::LanguageRtl,
                    _ => return Ok(Spec::FullScan),
                },
                annotation,
            }
        }
        "triple" => {
            arity(3)?;
            let part = |value: &Bound<'_, PyAny>| -> PyResult<Option<[u8; 32]>> {
                Ok(value.extract::<Vec<u8>>()?.try_into().ok())
            };
            let [Some(subject), Some(predicate), Some(object)] =
                [part(&rest[0])?, part(&rest[1])?, part(&rest[2])?]
            else {
                return Ok(Spec::FullScan);
            };
            Spec::Triple([subject, predicate, object])
        }
        "blank" => {
            arity(2)?;
            let label = rest[1].extract()?;
            let Some(segment) = representable(test.py(), rest[0].extract())? else {
                return Ok(Spec::FullScan);
            };
            Spec::Blank { segment, label }
        }
        other => {
            return Err(PyValueError::new_err(format!(
                "unknown summary test {other:?}: use range, iri, literal, triple or blank"
            )));
        }
    })
}

fn plan_dict<'py>(py: Python<'py>, selection: &SummarySelection) -> PyResult<Bound<'py, PyDict>> {
    let plan = selection.plan;
    let out = PyDict::new(py);
    out.set_item("segment", selection.segment)?;
    out.set_item("exclude", plan.exclude)?;
    out.set_item("first_frame", plan.first_frame)?;
    out.set_item("frame_count", plan.frame_count)?;
    out.set_item("kind", plan.kind)?;
    out.set_item(
        "summary_id",
        plan.summary_id.map(|id| PyBytes::new(py, &id)),
    )?;
    out.set_item("signer", plan.signer.map(|id| PyBytes::new(py, &id)))?;
    Ok(out)
}

/// Select the covered frames of every admitted segment summary of `data`
/// for `test`, in file order.
///
/// `test` is one of `("range", predicate, kind, low, high)` with `kind` one
/// of `"boolean"`, `"unsigned"`, `"integer"` or `"time"` (a time bound is
/// `(seconds, nanoseconds)`), `("iri", text)`, `("literal", lexical, form,
/// annotation)`, `("triple", subject_digest, predicate_digest,
/// object_digest)` or `("blank", segment, label)`. `held_keys` are
/// `(key_id, algorithm, public_key)` and `trusted_keys` key identifiers; an
/// exclusion needs a trusted key. Each plan states its file-relative
/// `segment` and the fields `exclude`, `first_frame`, `frame_count`, `kind`,
/// `summary_id` and `signer`. `first_frame` is a zero-based position among
/// the segment's ordinary frames, and `frame_count` gives the interval's
/// length in ordinary frames. This numbering starts after the opener and skips
/// transparent frames.
///
/// Reuse a plan only for the exact immutable bytes, test, registry, limits and
/// trust inputs that produced it. An inapplicable test, such as a `"decimal"`
/// range, gives a full-scan plan for each admitted summary. A plan with zero
/// frames and absent identifiers directs the caller to scan without pruning.
/// A range tuple missing a bound raises `ValueError` before the read. A read
/// refusal also raises `ValueError`.
#[pyfunction]
#[allow(
    clippy::needless_pass_by_value,
    reason = "pyo3 extracts each argument by value"
)]
#[expect(
    clippy::result_large_err,
    reason = "preserve the native read error across detachment without another allocation"
)]
#[pyo3(signature = (data, test, *, held_keys=Vec::new(), trusted_keys=Vec::new()))]
pub(crate) fn select_gts_summaries<'py>(
    py: Python<'py>,
    data: &Bound<'py, PyBytes>,
    test: &Bound<'py, PyAny>,
    held_keys: Vec<HeldKeyRow>,
    trusted_keys: Vec<Vec<u8>>,
) -> PyResult<Vec<Bound<'py, PyDict>>> {
    let spec = spec(test)?;
    let inputs = signature_inputs(&held_keys, &trusted_keys)?;
    let raw = data.as_bytes();
    let plans = py
        .detach(|| select_summaries(raw, ReadCapacity::default(), &inputs, &spec.test()))
        .map_err(native_gts_error)?;
    plans.iter().map(|plan| plan_dict(py, plan)).collect()
}
