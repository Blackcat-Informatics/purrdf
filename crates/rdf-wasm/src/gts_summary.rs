// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Selection of the frames a GTS segment summary covers.
//!
//! The function adapts flat arguments to `purrdf::gts::v2::select_summaries`
//! and its plans to objects. It adds no semantics: every case that is a full
//! scan in the engine is a full-scan plan here.

use purrdf::gts::v2::{
    HeldKey, ReadCapacity, SignatureInputs, SummaryBound, SummarySelection, SummaryTest, TermKey,
    TermKeyForm, select_summaries,
};
use purrdf_lex::allocation::{Memory, Resident, StorageError};
use wasm_bindgen::prelude::*;

use crate::operation::{native_diagnostic_to_js, native_diagnostic_to_js_with_message};

/// The plan of one admitted summary: the interval to skip when `exclude`,
/// the summary kind, and the identifiers the exclusion is conditional on.
#[wasm_bindgen(js_name = GtsSummaryPlan)]
#[derive(Debug)]
pub struct GtsSummaryPlan {
    selection: SummarySelection,
}

#[wasm_bindgen(js_class = GtsSummaryPlan)]
impl GtsSummaryPlan {
    /// The zero-based file-relative ordinal of the plan's segment.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn segment(&self) -> u64 {
        self.selection.segment
    }

    /// Whether the covered row frames are excluded from the scan.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn exclude(&self) -> bool {
        self.selection.plan.exclude
    }

    /// The first covered ordinary frame in this segment.
    #[wasm_bindgen(getter, js_name = firstFrame)]
    #[must_use]
    pub fn first_frame(&self) -> u64 {
        self.selection.plan.first_frame
    }

    /// The number of covered ordinary frames.
    #[wasm_bindgen(getter, js_name = frameCount)]
    #[must_use]
    pub fn frame_count(&self) -> u64 {
        self.selection.plan.frame_count
    }

    /// The summary kind: 1 for a value range, 2 for a membership filter, 0
    /// for a full scan.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn kind(&self) -> u64 {
        self.selection.plan.kind
    }

    /// The effective identifier of the summary, when the plan has one.
    /// # Errors
    /// Throws the allocator's refusal if the identifier cannot be copied.
    #[wasm_bindgen(getter, js_name = summaryId)]
    pub fn summary_id(&self) -> Result<Option<Vec<u8>>, JsValue> {
        self.selection
            .plan
            .summary_id
            .as_ref()
            .map(copy_identifier)
            .transpose()
    }

    /// The key identifier that authorizes the exclusion, when it does.
    /// # Errors
    /// Throws the allocator's refusal if the identifier cannot be copied.
    #[wasm_bindgen(getter)]
    pub fn signer(&self) -> Result<Option<Vec<u8>>, JsValue> {
        self.selection
            .plan
            .signer
            .as_ref()
            .map(copy_identifier)
            .transpose()
    }
}

pub(crate) fn copy_identifier(identifier: &[u8; 32]) -> Result<Vec<u8>, JsValue> {
    let mut output = Vec::new();
    Memory::new(&mut Resident)
        .reserve(&mut output, identifier.len())
        .map_err(|cause| native_diagnostic_to_js(cause.into()))?;
    output.extend_from_slice(identifier);
    Ok(output)
}

fn refuse(message: &str) -> JsError {
    JsError::new(message)
}

pub(crate) fn gts_error_to_js(error: impl purrdf_lex::error::NativeError + 'static) -> JsValue {
    native_diagnostic_to_js_with_message(purrdf_validate::native_error::diagnostic(
        "gts-operation-refused",
        error,
        None,
    ))
}

pub(crate) fn signature_inputs<'a>(
    held_key_ids: &[u8],
    held_algorithms: &[u8],
    held_public_keys: &'a [u8],
    held_public_key_lengths: &[u32],
    trusted_key_ids: &[u8],
) -> Result<SignatureInputs<'a>, JsValue> {
    let (held_ids, held_tail) = held_key_ids.as_chunks::<32>();
    if !held_tail.is_empty()
        || held_algorithms.len() != held_ids.len()
        || held_public_key_lengths.len() != held_ids.len()
    {
        return Err(refuse("the held key columns disagree in length").into());
    }
    let mut remaining = held_public_keys;
    let mut held = Vec::new();
    held.try_reserve_exact(held_ids.len())
        .map_err(gts_error_to_js)?;
    for ((&key_id, &algorithm), &length) in held_ids
        .iter()
        .zip(held_algorithms)
        .zip(held_public_key_lengths)
    {
        let length = usize::try_from(length).map_err(|_| refuse("a key is too long"))?;
        let (public_key, rest) = remaining
            .split_at_checked(length)
            .ok_or_else(|| refuse("the public key lengths exceed the key bytes"))?;
        remaining = rest;
        held.push(HeldKey {
            key_id,
            algorithm: u64::from(algorithm),
            public_key,
        });
    }
    if !remaining.is_empty() {
        return Err(refuse("the public key lengths leave key bytes unused").into());
    }
    let (trusted_ids, trusted_tail) = trusted_key_ids.as_chunks::<32>();
    if !trusted_tail.is_empty() {
        return Err(refuse("a trusted key id must be 32 bytes").into());
    }
    let mut trusted = Vec::new();
    trusted
        .try_reserve_exact(trusted_ids.len())
        .map_err(gts_error_to_js)?;
    trusted.extend_from_slice(trusted_ids);
    SignatureInputs::try_new(trusted, held).map_err(gts_error_to_js)
}

fn bound(kind: &str, value: &str) -> Option<SummaryBound> {
    Some(match kind {
        "boolean" => SummaryBound::Boolean(value.parse().ok()?),
        "unsigned" => SummaryBound::Unsigned(value.parse().ok()?),
        "integer" => SummaryBound::Integer(value.parse().ok()?),
        "time" => {
            let (seconds, nanoseconds) = value.split_once(':')?;
            SummaryBound::Time {
                seconds: seconds.parse().ok()?,
                nanoseconds: nanoseconds.parse().ok()?,
            }
        }
        _ => return None,
    })
}

/// Select the covered frames of every admitted segment summary of `bytes`
/// for one test, in file order.
///
/// `test` is `range`, `iri`, `literal`, `triple` or `blank`.
///
/// - `range`: `text` is the predicate IRI, `form` the bound kind (`boolean`,
///   `unsigned`, `integer` or `time`), and `low` and `high` the bounds as text
///   (`true`/`false`, a decimal, or `seconds:nanoseconds`).
/// - `iri`: `text` is the IRI.
/// - `literal`: `text` is the lexical form, `form` is `typed`, `language`,
///   `language-ltr` or `language-rtl`, and `annotation` the datatype IRI or
///   language tag.
/// - `triple`: `octets` holds the three 32-byte component digests.
/// - `blank`: `octets` is the label and `segment` the ordinal of its segment.
///
/// `heldKeyIds` are 32 bytes each, `heldAlgorithms` one code each, and the
/// public keys are concatenated and split by `heldPublicKeyLengths`.
/// `trustedKeyIds` are 32 bytes each. An exclusion needs a trusted key.
/// Reuse a plan only for the exact immutable bytes, test, registry, limits and trust
/// inputs that produced it. An unusable test operand gives a full scan.
/// # Errors
/// Throws for a refused read, an invalid argument or an allocation refusal.
#[wasm_bindgen(js_name = selectGtsSummaries)]
#[allow(
    clippy::too_many_arguments,
    reason = "the flat wasm ABI carries one test and key table without object inspection"
)]
pub fn select_gts_summaries(
    bytes: &[u8],
    test: &str,
    text: &str,
    annotation: &str,
    form: &str,
    low: &str,
    high: &str,
    octets: &[u8],
    #[wasm_bindgen(unchecked_param_type = "bigint")] segment: JsValue,
    held_key_ids: &[u8],
    held_algorithms: &[u8],
    held_public_keys: &[u8],
    held_public_key_lengths: &[u32],
    trusted_key_ids: &[u8],
) -> Result<Vec<GtsSummaryPlan>, JsValue> {
    let inputs = signature_inputs(
        held_key_ids,
        held_algorithms,
        held_public_keys,
        held_public_key_lengths,
        trusted_key_ids,
    )?;
    let literal_form = match form {
        "typed" => Some(TermKeyForm::Typed),
        "language" => Some(TermKeyForm::Language),
        "language-ltr" => Some(TermKeyForm::LanguageLtr),
        "language-rtl" => Some(TermKeyForm::LanguageRtl),
        _ => None,
    };
    let selection = match test {
        "range" => match (bound(form, low), bound(form, high)) {
            (Some(low), Some(high)) => SummaryTest::Range {
                predicate: text,
                low,
                high,
            },
            _ => SummaryTest::FullScan,
        },
        "iri" => SummaryTest::Term(TermKey::Iri(text)),
        "literal" => match literal_form {
            Some(form) => SummaryTest::Term(TermKey::Literal {
                lexical: text,
                form,
                annotation,
            }),
            None => SummaryTest::FullScan,
        },
        "triple" => match octets.as_chunks::<32>() {
            ([subject, predicate, object], []) => {
                SummaryTest::Term(TermKey::Triple([*subject, *predicate, *object]))
            }
            _ => SummaryTest::FullScan,
        },
        "blank" => {
            if !segment.is_bigint() {
                return Err(refuse("a blank test segment must be a bigint").into());
            }
            match u64::try_from(segment) {
                Ok(segment) => SummaryTest::Blank {
                    segment,
                    label: octets,
                },
                Err(_) => SummaryTest::FullScan,
            }
        }
        other => {
            return Err(refuse(&format!(
                "unknown summary test {other:?}: use range, iri, literal, triple or blank"
            ))
            .into());
        }
    };
    let plans = select_summaries(bytes, ReadCapacity::default(), &inputs, &selection)
        .map_err(gts_error_to_js)?;
    Memory::new(&mut Resident)
        .try_map(plans, |selection, _| {
            Ok::<_, StorageError>(GtsSummaryPlan { selection })
        })
        .map_err(|cause| native_diagnostic_to_js(cause.into()))
}
