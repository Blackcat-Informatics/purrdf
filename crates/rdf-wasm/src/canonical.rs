// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Explicit synchronous canonical-search requests and immutable receipt envelopes.

use crate::operation::{CodedError, native_json};
use purrdf_core::CanonicalizationControl;
use purrdf_validate::canonical::{execute, native_canonical_cause, parse_policy, receipts_json};
use wasm_bindgen::{JsCast, prelude::*};

/// An original native cause that retains its immutable payload and admission owner.
#[wasm_bindgen]
#[derive(Debug)]
pub struct CanonicalCause {
    cause: purrdf_core::CanonError,
}

#[wasm_bindgen]
impl CanonicalCause {
    /// Exact fields read from the original owned native cause.
    #[wasm_bindgen(getter)]
    pub fn json(&self) -> Result<String, JsError> {
        native_json(&self.cause).map_err(|error| JsError::new(&error.to_string()))
    }
}

impl From<purrdf_core::CanonError> for CanonicalCause {
    fn from(cause: purrdf_core::CanonError) -> Self {
        Self { cause }
    }
}

/// The original host value and this request's immutable execution-receipt JSON.
#[wasm_bindgen]
#[derive(Debug)]
pub struct CanonicalResult {
    value: JsValue,
    canonicalization_json: String,
}

#[wasm_bindgen]
impl CanonicalResult {
    /// The operation's original value. Canonical document contents are unchanged.
    #[wasm_bindgen(getter)]
    pub fn value(&self) -> JsValue {
        self.value.clone()
    }

    /// Ordered per-run execution evidence, with exact decimal-string counters.
    #[wasm_bindgen(getter, js_name = canonicalizationJson)]
    pub fn canonicalization_json(&self) -> String {
        self.canonicalization_json.clone()
    }
}

impl CanonicalResult {
    pub(crate) const fn new(value: JsValue, canonicalization_json: String) -> Self {
        Self {
            value,
            canonicalization_json,
        }
    }
}

pub(crate) fn run<T, E>(
    policy_text: &str,
    cancel: Option<&crate::query::CancellationToken>,
    operation: impl FnOnce(&mut CanonicalizationControl<'_>) -> Result<T, E>,
) -> Result<(T, String), JsValue>
where
    E: std::error::Error + 'static,
{
    run_with(policy_text, cancel, operation, |error| {
        JsError::new(&error.to_string()).into()
    })
}

pub(crate) fn run_with<T, E>(
    policy_text: &str,
    cancel: Option<&crate::query::CancellationToken>,
    operation: impl FnOnce(&mut CanonicalizationControl<'_>) -> Result<T, E>,
    map_error: impl FnOnce(E) -> JsValue,
) -> Result<(T, String), JsValue>
where
    E: std::error::Error + 'static,
{
    let policy = parse_policy(policy_text).map_err(|error| {
        let diagnostic = purrdf_validate::native_error::diagnostic("canonical-policy", error, None);
        attach_evidence(
            crate::operation::native_diagnostic_to_js_with_message(diagnostic),
            "[]",
            None,
        )
    })?;
    let executed = execute(
        policy,
        cancel.map(|signal| signal as &dyn purrdf_core::StopSignal),
        operation,
    );
    let receipts = receipts_json(&executed.receipts).to_string();
    match executed.result {
        Ok(value) => Ok((value, receipts)),
        Err(error) => {
            let cause = native_canonical_cause(&error).cloned();
            Err(attach_evidence(map_error(error), &receipts, cause.as_ref()))
        }
    }
}

pub(crate) fn attach_evidence(
    refused: JsValue,
    receipts: &str,
    cause: Option<&purrdf_core::CanonError>,
) -> JsValue {
    let error = refused.unchecked_ref::<CodedError>();
    error.attach(
        "canonicalizationJson",
        "canonicalizationJsonError",
        Ok(JsValue::from_str(receipts)),
    );
    let Some(cause) = cause else {
        return refused;
    };
    // A specialized rejection can already own a native cause. Never
    // replace it or retry a rendering that the first adapter refused.
    for key in ["nativeCauseJsonError", "nativeCauseJson"] {
        match crate::host::reflect_get(&refused, key) {
            Ok(existing) if existing.is_undefined() => {}
            Ok(_) => return refused,
            Err(failure) => {
                error.set_failure("nativeCauseJsonError", &failure);
                return refused;
            }
        }
    }
    let owner = CanonicalCause::from(cause.clone());
    error.attach(
        "nativeCauseJson",
        "nativeCauseJsonError",
        owner.json().map(JsValue::from).map_err(JsValue::from),
    );
    error.attach("nativeCause", "nativeCauseError", Ok(owner.into()));
    refused
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The retained original cause publishes its exact fields; a source that
    /// changed a term's length between reads has its own code there, apart from
    /// another refusal's.
    #[test]
    fn source_inconsistent_cause_publishes_its_own_code() {
        let inconsistent = CanonicalCause::from(
            purrdf_core::CanonError::<std::convert::Infallible>::SourceInconsistent,
        );
        assert!(
            inconsistent
                .json()
                .ok()
                .unwrap()
                .contains("canonical-source-inconsistent")
        );
        let stopped =
            CanonicalCause::from(purrdf_core::CanonError::<std::convert::Infallible>::Stopped);
        assert!(
            !stopped
                .json()
                .ok()
                .unwrap()
                .contains("canonical-source-inconsistent")
        );
    }
}
