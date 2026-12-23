// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use purrdf::gts::reader::{GtsReadLimitError, GtsReadLimits as NativeReadLimits};
use purrdf_validate::shard_query::{ShardInputs, ShardPlan, ShardQueries};
use wasm_bindgen::prelude::*;

use crate::dataset::GtsReadLimits;
use crate::gts_sources::{bigint, identifier32};
use crate::gts_summary::gts_error_to_js;
use crate::host::{ByteCaptureError, ByteView};
use crate::operation::{native_diagnostic_to_js, native_json};
use crate::query::GtsQueryGovernors;

fn view(input: &JsValue) -> Result<ByteView, JsValue> {
    ByteView::capture(input).map_err(capture_error)
}

fn capture_error(error: ByteCaptureError) -> JsValue {
    match error {
        ByteCaptureError::Host(cause) => cause,
        ByteCaptureError::Storage(cause) => native_diagnostic_to_js(cause.into()),
        ByteCaptureError::Length => JsError::new("invalid GTS shard byte length").into(),
        ByteCaptureError::Limit { maximum, actual } => gts_error_to_js(GtsReadLimitError::input(
            actual,
            NativeReadLimits {
                encoded_input_bytes: maximum,
                ..NativeReadLimits::DEFAULT
            },
        )),
    }
}

/// Immutable files and independent pins for a public P10 shard set.
#[wasm_bindgen]
#[derive(Debug)]
pub struct GtsShardInputs(ShardInputs);

#[wasm_bindgen]
impl GtsShardInputs {
    /// Begin a set under the supplied read limits.
    #[wasm_bindgen(constructor)]
    #[must_use]
    pub fn new(limits: &GtsReadLimits) -> Self {
        Self(ShardInputs::new(limits.inner))
    }

    /// Supply the set publication first, then each pinned member and its source.
    ///
    /// # Errors
    /// Throws for an invalid pin length or a storage or input limit.
    pub fn add(
        &mut self,
        publication: &[u8],
        state: &[u8],
        #[wasm_bindgen(unchecked_param_type = "Uint8Array")] bytes: &JsValue,
        #[wasm_bindgen(unchecked_param_type = "Uint8Array")] source: &JsValue,
    ) -> Result<(), JsValue> {
        let bytes = view(bytes)?;
        let source = view(source)?;
        let mut file = self
            .0
            .allocate(
                identifier32(publication)?,
                identifier32(state)?,
                bytes.length,
                source.length,
            )
            .map_err(native_diagnostic_to_js)?;
        bytes.copy_into(&mut file.bytes)?;
        source.copy_into(&mut file.source)?;
        self.0.add(file).map_err(native_diagnostic_to_js)
    }

    /// Consume these inputs to verify the requested projection and page families.
    ///
    /// # Errors
    /// Throws for an invalid selection, file, derivation or resource refusal.
    pub fn certify(
        self,
        history: &[u8],
        projection: &str,
        pages: &[u64],
    ) -> Result<GtsShardSet, JsValue> {
        self.0
            .certify(identifier32(history)?, projection, pages)
            .map(GtsShardSet)
            .map_err(native_diagnostic_to_js)
    }
}

/// Locally certified public set. Query limits start fresh on every call.
#[wasm_bindgen]
#[derive(Debug)]
pub struct GtsShardSet(ShardQueries);

#[wasm_bindgen]
impl GtsShardSet {
    /// Export the strict public reconstruction for independent authentication.
    ///
    /// # Errors
    /// Throws on output overflow or storage refusal.
    pub fn receipt(&self) -> Result<Vec<u8>, JsValue> {
        self.0.receipt().map_err(native_diagnostic_to_js)
    }

    /// Authenticate the public set and receipt with a trusted JSON approval.
    /// Each copy reports its byte count and the remaining encoded input budget.
    ///
    /// # Errors
    /// Throws on invalid selection, untrusted bytes, capacity or transport failure.
    pub fn reopen(
        #[wasm_bindgen(unchecked_param_type = "Uint8Array")] set: &JsValue,
        #[wasm_bindgen(unchecked_param_type = "Uint8Array")] receipt: &JsValue,
        #[wasm_bindgen(unchecked_param_type = "Uint8Array")] approval: &JsValue,
        limits: &GtsReadLimits,
    ) -> Result<Self, JsValue> {
        let limit = limits.inner.encoded_input_bytes;
        let set = view(set)?.copy(limit).map_err(capture_error)?;
        let remaining = limit - set.bytes.len();
        let receipt = view(receipt)?.copy(remaining).map_err(capture_error)?;
        let approval = view(approval)?
            .copy(remaining - receipt.bytes.len())
            .map_err(capture_error)?;
        ShardQueries::reopen(set.bytes, &receipt.bytes, &approval.bytes, limits.inner)
            .map(Self)
            .map_err(native_diagnostic_to_js)
    }

    /// Release this publication for all future reads on this handle.
    /// Return false if it is unknown or already released.
    ///
    /// # Errors
    /// Throws for an invalid pin length.
    #[wasm_bindgen(js_name = releaseMember)]
    pub fn release_member(&mut self, publication: &[u8]) -> Result<bool, JsValue> {
        Ok(self.0.release_member(&identifier32(publication)?))
    }

    /// Return verified rank witnesses and the complete consultation transcript.
    ///
    /// # Errors
    /// Throws on unsupported algebra, an invalid limit, failed read or rendering failure.
    #[wasm_bindgen(js_name = queryEvidenceJson)]
    pub fn query_evidence_json(
        &self,
        query: &str,
        #[wasm_bindgen(unchecked_param_type = "bigint")] workspace: &JsValue,
        mode: &str,
        read: &JsValue,
    ) -> Result<String, JsValue> {
        let workspace = bigint(workspace)?;
        let plan = ShardPlan::prepare(query).map_err(native_diagnostic_to_js)?;
        let answer = if read.is_null() {
            self.0
                .query_evidence(&plan, mode, workspace)
                .map_err(native_diagnostic_to_js)?
        } else {
            self.0.query_evidence_ranges(
                &plan,
                mode,
                workspace,
                |pin, start, target| {
                    let bytes = crate::host::read_gts_range(read, pin, start, target.len() as u64)?;
                    if bytes.is_null() {
                        return Ok(None);
                    }
                    let bytes = view(&bytes)?;
                    if bytes.length == target.len() {
                        bytes.copy_into(target)?;
                    }
                    Ok(Some(bytes.length))
                },
                |diagnostic, cause| {
                    let error = native_diagnostic_to_js(diagnostic);
                    if let Some(cause) = cause {
                        error
                            .unchecked_ref::<crate::operation::CodedError>()
                            .attach("cause", "causeError", Ok(cause));
                    }
                    error
                },
            )?
        };
        native_json(&answer).map_err(gts_error_to_js)
    }

    /// Govern strict SPARQL and return the answer bound and paired receipts.
    ///
    /// # Errors
    /// Throws for invalid options, a stop signal, a query or access failure
    /// or a rendering failure.
    #[wasm_bindgen(js_name = queryGovernedJson)]
    pub fn query_governed_json(
        &self,
        query: &str,
        mode: &str,
        #[wasm_bindgen(unchecked_param_type = "bigint")] workspace: &JsValue,
        governors: GtsQueryGovernors,
    ) -> Result<String, JsValue> {
        let GtsQueryGovernors(governors) = governors;
        let answer = self
            .0
            .query_governed(query, mode, bigint(workspace)?, &governors)
            .map_err(native_diagnostic_to_js)?;
        native_json(&answer).map_err(gts_error_to_js)
    }

    /// Return the complete SPARQL result and its evidence as native record JSON.
    ///
    /// # Errors
    /// Throws on invalid options, a query or access failure, or failed rendering.
    #[wasm_bindgen(js_name = queryJson)]
    pub fn query_json(
        &self,
        query: &str,
        mode: &str,
        #[wasm_bindgen(unchecked_param_type = "bigint")] workspace: &JsValue,
    ) -> Result<String, JsValue> {
        let answer = self
            .0
            .query(query, mode, bigint(workspace)?)
            .map_err(native_diagnostic_to_js)?;
        native_json(&answer).map_err(gts_error_to_js)
    }
}
