// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use purrdf_validate::shard_query::{ShardInputs, ShardQueries};
use wasm_bindgen::prelude::*;

use crate::dataset::GtsReadLimits;
use crate::gts_sources::{bigint, identifier32};
use crate::gts_summary::gts_error_to_js;
use crate::host::{ByteCaptureError, ByteView};
use crate::operation::native_diagnostic_to_js;

fn view(input: &JsValue) -> Result<ByteView, JsValue> {
    ByteView::capture(input).map_err(|error| match error {
        ByteCaptureError::Host(cause) => cause,
        ByteCaptureError::Storage(cause) => native_diagnostic_to_js(cause.into()),
        ByteCaptureError::Length | ByteCaptureError::Limit { .. } => {
            JsError::new("invalid GTS shard byte length").into()
        }
    })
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
        purrdf_validate::native_error::to_json(&answer)
            .map(|value| value.to_string())
            .map_err(gts_error_to_js)
    }
}
