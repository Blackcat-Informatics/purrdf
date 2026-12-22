// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Exact statement queries through the Wasm host boundary.

use core::cell::RefCell;

use purrdf::gts::authenticated_gts_read_limits_v1;
use purrdf::gts::reader::GtsReadLimitError;
use purrdf::gts::v2::{
    SourceQueryTerms, StatementOccurrence, StatementPattern, StatementQuery, StatementQueryRead,
};
use purrdf_lex::allocation::{Memory, Resident, Shared, StorageError};
use wasm_bindgen::prelude::*;

use super::{GtsSourceTerms, bigint, capture_error, terms};
use crate::dataset::GtsReadLimits;
use crate::gts_summary::{gts_error_to_js, signature_inputs};
use crate::host::CapturedBytes;
use crate::operation::native_diagnostic_to_js;

/// A statement conjunction over exact terms from one source arena.
#[wasm_bindgen]
#[derive(Debug)]
pub struct GtsStatementPattern {
    terms: Shared<RefCell<SourceQueryTerms>>,
    pattern: StatementPattern,
}

impl GtsStatementPattern {
    pub(crate) fn operands(&self) -> Result<core::cell::Ref<'_, SourceQueryTerms>, JsValue> {
        self.terms.try_borrow().map_err(|_| terms::busy())
    }

    pub(crate) const fn pattern(&self) -> StatementPattern {
        self.pattern
    }
}

#[wasm_bindgen]
impl GtsStatementPattern {
    /// Resolve a pattern while retaining its arena independently of the
    /// original wrapper. An absent handle leaves the corresponding term open.
    ///
    /// # Errors
    /// Throws for malformed or unbound handles or refused arena ownership.
    #[wasm_bindgen(constructor)]
    pub fn new(
        terms: &GtsSourceTerms,
        #[wasm_bindgen(unchecked_param_type = "bigint")] subject: Option<JsValue>,
        #[wasm_bindgen(unchecked_param_type = "bigint")] predicate: Option<JsValue>,
        #[wasm_bindgen(unchecked_param_type = "bigint")] object: Option<JsValue>,
        #[wasm_bindgen(unchecked_param_type = "bigint")] annotation_predicate: Option<JsValue>,
        #[wasm_bindgen(unchecked_param_type = "bigint")] annotation_object: Option<JsValue>,
    ) -> Result<Self, JsValue> {
        let handle = |value: Option<JsValue>| value.as_ref().map(bigint).transpose();
        let pattern = terms
            .inner
            .try_borrow()
            .map_err(|_| terms::busy())?
            .statement_pattern(
                [handle(subject)?, handle(predicate)?, handle(object)?],
                [handle(annotation_predicate)?, handle(annotation_object)?],
            )
            .map_err(gts_error_to_js)?;
        Ok(Self {
            terms: terms.inner.try_clone().map_err(gts_error_to_js)?,
            pattern,
        })
    }
}

/// The physical occurrences selected by an exact statement query.
#[wasm_bindgen]
#[derive(Debug)]
pub struct GtsStatementSelection {
    rows: Vec<StatementOccurrence>,
    examined: u64,
}

#[wasm_bindgen]
impl GtsStatementSelection {
    /// Physical rows considered after applying signed postings.
    #[wasm_bindgen(getter, js_name = examinedRows)]
    #[must_use]
    pub fn examined_rows(&self) -> u64 {
        self.examined
    }

    /// Each selected row gives its segment, position, ordinal, annotation
    /// count, hidden flag and sealed flag. A count of zero identifies a
    /// binding. Flags are zero or one.
    ///
    /// # Errors
    /// Throws if the row buffer cannot be copied.
    #[wasm_bindgen(getter)]
    pub fn rows(&self) -> Result<Vec<u64>, JsValue> {
        let length = self
            .rows
            .len()
            .checked_mul(6)
            .ok_or_else(|| native_diagnostic_to_js(StorageError::SizeOverflow.into()))?;
        let mut output = Vec::new();
        Memory::new(&mut Resident)
            .reserve(&mut output, length)
            .map_err(|error| native_diagnostic_to_js(error.into()))?;
        for &row in &self.rows {
            let [position, ordinal] = row.location;
            output.extend_from_slice(&[
                row.segment,
                position,
                ordinal,
                row.annotation_count().unwrap_or(0),
                u64::from(row.hidden),
                u64::from(row.sealed),
            ]);
        }
        Ok(output)
    }
}

/// Select exact statements from a complete clear generation two source.
/// The caller authenticates the audience and supplies the same key columns
/// as for source index selection. Suppressed rows participate in the answer
/// only when `includeHidden` is true. Unopened sealed content throws a
/// native read error. Generation one returns `undefined`.
///
/// # Errors
/// Throws for malformed input, a native read refusal or an allocation failure.
#[wasm_bindgen(js_name = selectGtsStatements)]
#[expect(
    clippy::too_many_arguments,
    reason = "the typed ABI carries query limits and key columns"
)]
pub fn select_gts_statements(
    #[wasm_bindgen(unchecked_param_type = "Uint8Array")] data: &JsValue,
    audience: &[u8],
    pattern: &GtsStatementPattern,
    include_hidden: bool,
    read_limits: &GtsReadLimits,
    #[wasm_bindgen(unchecked_param_type = "bigint")] payload_limit: &JsValue,
    #[wasm_bindgen(unchecked_param_type = "bigint")] location_limit: &JsValue,
    held_key_ids: &[u8],
    held_algorithms: &[u8],
    held_public_keys: &[u8],
    held_public_key_lengths: &[u32],
    trusted_key_ids: &[u8],
) -> Result<Option<GtsStatementSelection>, JsValue> {
    let limits = read_limits.inner;
    let data = CapturedBytes::capture(data, limits.encoded_input_bytes)
        .map_err(|error| capture_error(error, limits))?;
    let terms = pattern.operands()?;
    let query = StatementQuery {
        operands: terms.fold(),
        pattern: pattern.pattern,
        include_hidden,
        payload_limit: bigint(payload_limit)?,
        location_limit: bigint(location_limit)?,
    };
    let signatures = signature_inputs(
        held_key_ids,
        held_algorithms,
        held_public_keys,
        held_public_key_lengths,
        trusted_key_ids,
    )?;
    let Some(source) = StatementQueryRead::read(
        &data.bytes,
        authenticated_gts_read_limits_v1(limits),
        &signatures,
        None,
        audience,
    )
    .map_err(gts_error_to_js)?
    else {
        return Ok(None);
    };
    let matches = source.select(query).map_err(gts_error_to_js)?;
    if matches.rows().len() > limits.rows {
        return Err(gts_error_to_js(GtsReadLimitError::rows(
            matches.rows().len(),
            limits,
        )));
    }
    Ok(Some(GtsStatementSelection {
        examined: matches.examined_rows() as u64,
        rows: matches.into_rows(),
    }))
}
