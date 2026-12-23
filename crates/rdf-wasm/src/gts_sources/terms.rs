// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::cell::{RefCell, RefMut};

use purrdf::RdfTextDirection;
use purrdf::gts::v2::{LiteralDirection, SourceQueryTerms};
use purrdf_lex::allocation::Shared;
use wasm_bindgen::prelude::*;

use super::bigint;
use crate::dataset::GtsReadLimits;
use crate::gts_summary::gts_error_to_js;
use crate::host::{ByteCaptureError, ByteView, CapturedBytes};
use crate::operation::coded_type_error;

/// An arena of exact external terms for GTS source queries.
#[wasm_bindgen]
#[derive(Debug)]
pub struct GtsSourceTerms {
    pub(super) inner: Shared<RefCell<SourceQueryTerms>>,
}

#[wasm_bindgen]
impl GtsSourceTerms {
    /// Make an arena with the configured term-count and decoded byte limits.
    ///
    /// # Errors
    /// Throws if the arena allocation is refused.
    #[wasm_bindgen(constructor)]
    pub fn new(read_limits: &GtsReadLimits) -> Result<Self, JsValue> {
        Shared::try_new(RefCell::new(SourceQueryTerms::new(read_limits.inner)))
            .map(|inner| Self { inner })
            .map_err(gts_error_to_js)
    }

    /// Add an exact UTF-8 IRI and return its arena handle.
    ///
    /// # Errors
    /// Throws for malformed input or a native arena refusal.
    #[wasm_bindgen(js_name = addIri)]
    pub fn add_iri(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Uint8Array")] utf8: &JsValue,
    ) -> Result<u64, JsValue> {
        let mut terms = self.write()?;
        let utf8 = capture(&terms, utf8)?;
        terms.add_iri(&utf8.bytes).map_err(gts_error_to_js)
    }

    /// Add a blank with its file-relative segment and opaque label.
    ///
    /// # Errors
    /// Throws for malformed input or a native arena refusal.
    #[wasm_bindgen(js_name = addBlank)]
    pub fn add_blank(
        &self,
        #[wasm_bindgen(unchecked_param_type = "bigint")] segment: &JsValue,
        #[wasm_bindgen(unchecked_param_type = "Uint8Array")] label: &JsValue,
    ) -> Result<u64, JsValue> {
        let segment = bigint(segment)?;
        let mut terms = self.write()?;
        let label = capture(&terms, label)?;
        terms
            .add_blank(segment, &label.bytes)
            .map_err(gts_error_to_js)
    }

    /// Add a UTF-8 literal whose datatype is an earlier IRI handle.
    ///
    /// # Errors
    /// Throws for malformed input, an invalid datatype or a native arena refusal.
    #[wasm_bindgen(js_name = addTyped)]
    pub fn add_typed(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Uint8Array")] lexical: &JsValue,
        #[wasm_bindgen(unchecked_param_type = "bigint")] datatype: &JsValue,
    ) -> Result<u64, JsValue> {
        let datatype = bigint(datatype)?;
        let mut terms = self.write()?;
        terms.datatype(datatype).map_err(gts_error_to_js)?;
        let lexical = capture(&terms, lexical)?;
        terms
            .add_typed(&lexical.bytes, datatype)
            .map_err(gts_error_to_js)
    }

    /// Add a language literal with exact UTF-8 fields and optional direction.
    ///
    /// # Errors
    /// Throws for malformed input or a native arena refusal.
    #[wasm_bindgen(js_name = addLanguage)]
    pub fn add_language(
        &self,
        #[wasm_bindgen(unchecked_param_type = "Uint8Array")] lexical: &JsValue,
        #[wasm_bindgen(unchecked_param_type = "Uint8Array")] language: &JsValue,
        #[wasm_bindgen(unchecked_param_type = "'ltr' | 'rtl'")] direction: Option<JsValue>,
    ) -> Result<u64, JsValue> {
        let direction = match direction {
            None => None,
            Some(value) if value == JsValue::from_str(RdfTextDirection::Ltr.as_str()) => {
                Some(LiteralDirection::LeftToRight)
            }
            Some(value) if value == JsValue::from_str(RdfTextDirection::Rtl.as_str()) => {
                Some(LiteralDirection::RightToLeft)
            }
            Some(_) => return Err(JsError::new("direction must be 'ltr' or 'rtl'").into()),
        };
        let mut terms = self.write()?;
        let allowance = terms.remaining_bytes().map_err(gts_error_to_js)?;
        let lexical = ByteView::capture(lexical).map_err(capture_error)?;
        let language = ByteView::capture(language).map_err(capture_error)?;
        terms
            .check_size(lexical.length as u128 + language.length as u128)
            .map_err(gts_error_to_js)?;
        let lexical = lexical.copy(allowance).map_err(capture_error)?;
        let language = language
            .copy(allowance - lexical.bytes.len())
            .map_err(capture_error)?;
        terms
            .add_language(&lexical.bytes, &language.bytes, direction)
            .map_err(gts_error_to_js)
    }

    /// Add a triple term using three earlier arena handles.
    ///
    /// # Errors
    /// Throws for malformed, unbound or positionally invalid input or a native refusal.
    #[wasm_bindgen(js_name = addTriple)]
    pub fn add_triple(
        &self,
        #[wasm_bindgen(unchecked_param_type = "bigint")] subject: &JsValue,
        #[wasm_bindgen(unchecked_param_type = "bigint")] predicate: &JsValue,
        #[wasm_bindgen(unchecked_param_type = "bigint")] object: &JsValue,
    ) -> Result<u64, JsValue> {
        self.write()?
            .add_triple([bigint(subject)?, bigint(predicate)?, bigint(object)?])
            .map_err(gts_error_to_js)
    }
}

impl GtsSourceTerms {
    fn write(&self) -> Result<RefMut<'_, SourceQueryTerms>, JsValue> {
        self.inner.try_borrow_mut().map_err(|_| busy())
    }
}

pub(super) fn busy() -> JsValue {
    coded_type_error(
        "GTS source terms are already borrowed",
        "gts-source-terms-busy",
    )
}

fn capture(terms: &SourceQueryTerms, value: &JsValue) -> Result<CapturedBytes, JsValue> {
    let remaining = terms.remaining_bytes().map_err(gts_error_to_js)?;
    let view = ByteView::capture(value).map_err(capture_error)?;
    terms
        .check_size(view.length as u128)
        .map_err(gts_error_to_js)?;
    view.copy(remaining).map_err(capture_error)
}

fn capture_error(error: ByteCaptureError) -> JsValue {
    match error {
        ByteCaptureError::Host(error) => error,
        ByteCaptureError::Length => coded_type_error(
            "GTS source term byte length exceeds the portable unsigned range",
            "gts-source-term-length",
        ),
        ByteCaptureError::Limit { .. } => coded_type_error(
            "GTS source term byte length exceeds its admitted allowance",
            "gts-source-term-length",
        ),
        ByteCaptureError::Storage(error) => gts_error_to_js(error),
    }
}
