// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Whole-image source selection through the JavaScript host boundary.

use purrdf::gts::authenticated_gts_read_limits_v1;
use purrdf::gts::reader::{GtsReadLimitError, GtsReadLimits as NativeReadLimits};
use purrdf::gts::v2::{
    BindingSourceProbe, Referent, SourceIndexRequest, SourceSelection, SourceSelectionProbe,
    TypedValue, select_source_index,
};
use purrdf_lex::allocation::{Memory, Resident, StorageError, string_with_reserve};
use wasm_bindgen::prelude::*;

use crate::dataset::GtsReadLimits;
use crate::gts_summary::{copy_identifier, gts_error_to_js, signature_inputs};
use crate::host::{ByteCaptureError, CapturedBytes};
use crate::operation::{coded_type_error, native_diagnostic_to_js};

#[derive(Debug)]
enum Probe {
    Iri(String),
    Blank { segment: u64, label: Vec<u8> },
    Referent(Referent),
    Declaration([u8; 32]),
    ScalarRange([TypedValue<'static>; 2]),
    OctetRange([Vec<u8>; 2]),
}

/// An immutable binding or typed value source test.
#[wasm_bindgen]
#[derive(Debug)]
pub struct GtsSourceProbe {
    inner: Probe,
}

#[wasm_bindgen]
impl GtsSourceProbe {
    /// Test for a binding of the exact GTS IRI text.
    #[wasm_bindgen(js_name = bindingIri)]
    #[must_use]
    pub fn binding_iri(iri: String) -> Self {
        Self {
            inner: Probe::Iri(iri),
        }
    }

    /// Test for a binding of an opaque blank label in one segment.
    ///
    /// # Errors
    /// Throws unless `segment` is an unsigned 64-bit BigInt.
    #[wasm_bindgen(js_name = bindingBlank)]
    pub fn binding_blank(
        #[wasm_bindgen(unchecked_param_type = "bigint")] segment: &JsValue,
        label: Vec<u8>,
    ) -> Result<Self, JsValue> {
        Ok(Self {
            inner: Probe::Blank {
                segment: bigint(segment)?,
                label,
            },
        })
    }

    /// Test for a binding to a blob, frame or state, or for a blob declaration.
    ///
    /// # Errors
    /// Throws for an unknown kind or a digest of a length other than 32.
    #[wasm_bindgen(js_name = bindingTarget)]
    pub fn binding_target(kind: &str, identifier: &[u8]) -> Result<Self, JsValue> {
        let id = identifier
            .try_into()
            .map_err(|_| JsError::new("a source identifier must contain 32 bytes"))?;
        let inner = match kind {
            "blob" => Probe::Referent(Referent::Blob(id)),
            "frame" => Probe::Referent(Referent::Frame(id)),
            "state" => Probe::Referent(Referent::State(id)),
            "declaration" => Probe::Declaration(id),
            _ => return Err(JsError::new("unknown source target kind").into()),
        };
        Ok(Self { inner })
    }

    /// Test an inclusive boolean, unsigned integer or signed integer range.
    /// Use BigInt for integer endpoints.
    ///
    /// # Errors
    /// Throws for an unsupported kind or an endpoint outside the native type.
    #[wasm_bindgen(js_name = scalarRange)]
    pub fn scalar_range(
        kind: &str,
        #[wasm_bindgen(unchecked_param_type = "boolean | bigint")] lower: &JsValue,
        #[wasm_bindgen(unchecked_param_type = "boolean | bigint")] upper: &JsValue,
    ) -> Result<Self, JsValue> {
        let scalar = |value: &JsValue| match kind {
            "boolean" => value
                .as_bool()
                .map(TypedValue::Boolean)
                .ok_or_else(|| JsError::new("a boolean endpoint must be a boolean").into()),
            "unsigned" => bigint(value).map(TypedValue::Unsigned),
            "integer" => bigint(value).map(TypedValue::Integer),
            _ => Err(JsError::new("unknown typed value range kind").into()),
        };
        Ok(Self {
            inner: Probe::ScalarRange([scalar(lower)?, scalar(upper)?]),
        })
    }

    /// Test an inclusive timestamp range. Each endpoint has seconds and
    /// fractional nanoseconds.
    ///
    /// # Errors
    /// Throws unless seconds are signed 64-bit BigInts and nanoseconds are
    /// unsigned 32-bit BigInts.
    #[wasm_bindgen(js_name = timeRange)]
    pub fn time_range(
        #[wasm_bindgen(unchecked_param_type = "bigint")] lower_seconds: &JsValue,
        #[wasm_bindgen(unchecked_param_type = "bigint")] lower_nanoseconds: &JsValue,
        #[wasm_bindgen(unchecked_param_type = "bigint")] upper_seconds: &JsValue,
        #[wasm_bindgen(unchecked_param_type = "bigint")] upper_nanoseconds: &JsValue,
    ) -> Result<Self, JsValue> {
        let timestamp = |seconds: &JsValue, nanoseconds: &JsValue| {
            let nanoseconds = u32::try_from(bigint::<u64>(nanoseconds)?)
                .map_err(|_| JsError::new("nanoseconds exceed the unsigned 32-bit range"))?;
            Ok::<_, JsValue>(TypedValue::Time {
                seconds: bigint(seconds)?,
                nanoseconds,
            })
        };
        Ok(Self {
            inner: Probe::ScalarRange([
                timestamp(lower_seconds, lower_nanoseconds)?,
                timestamp(upper_seconds, upper_nanoseconds)?,
            ]),
        })
    }

    /// Test identical octet endpoints. The caller verifies the exact bytes
    /// of digest candidates. Distinct endpoints yield a full scan.
    #[wasm_bindgen(js_name = octetRange)]
    #[must_use]
    pub fn octet_range(lower: Vec<u8>, upper: Vec<u8>) -> Self {
        Self {
            inner: Probe::OctetRange([lower, upper]),
        }
    }
}

fn bigint<T: TryFrom<JsValue>>(value: &JsValue) -> Result<T, JsValue> {
    if !value.is_bigint() {
        return Err(
            JsError::new("a source position, limit or numeric endpoint must be a BigInt").into(),
        );
    }
    T::try_from(value.clone()).map_err(|_| {
        JsError::new("a source position, limit or numeric endpoint exceeds its native range").into()
    })
}

impl GtsSourceProbe {
    fn native(&self) -> SourceSelectionProbe<'_> {
        let binding = match &self.inner {
            Probe::Iri(text) => BindingSourceProbe::TermIri(text),
            Probe::Blank { segment, label } => BindingSourceProbe::TermBlank {
                segment: *segment,
                label,
            },
            Probe::Referent(value) => BindingSourceProbe::Referent(value),
            Probe::Declaration(id) => BindingSourceProbe::Declaration(id),
            Probe::ScalarRange(range) => return SourceSelectionProbe::TypedValue(*range),
            Probe::OctetRange([lower, upper]) => {
                return SourceSelectionProbe::TypedValue([
                    TypedValue::Octets(lower),
                    TypedValue::Octets(upper),
                ]);
            }
        };
        SourceSelectionProbe::Binding(binding)
    }
}

/// Selection at one exact source index coordinate.
#[wasm_bindgen]
#[derive(Debug)]
pub struct GtsSourceIndexPlan {
    selection: SourceSelection,
}

#[wasm_bindgen]
impl GtsSourceIndexPlan {
    /// Requested file-relative segment ordinal.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn segment(&self) -> u64 {
        self.selection.segment
    }

    /// Requested ordinary source index position.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn position(&self) -> u64 {
        self.selection.position
    }

    /// Requested source index family code.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn family(&self) -> u32 {
        self.selection.family as u32
    }

    /// Native scan, order or restrict decision.
    ///
    /// # Errors
    /// Throws if the decision cannot be copied.
    #[wasm_bindgen(getter)]
    pub fn decision(&self) -> Result<String, JsValue> {
        string_with_reserve(
            self.selection.plan.decision.label(),
            String::try_reserve_exact,
        )
        .map_err(gts_error_to_js)
    }

    /// First ordinary frame covered by the verified plan.
    #[wasm_bindgen(getter, js_name = firstFrame)]
    #[must_use]
    pub fn first_frame(&self) -> u64 {
        self.selection.plan.first_frame
    }

    /// Number of ordinary frames covered by the verified plan.
    #[wasm_bindgen(getter, js_name = frameCount)]
    #[must_use]
    pub fn frame_count(&self) -> u64 {
        self.selection.plan.frame_count
    }

    /// Independently owned pairs of ordinary frame and physical record
    /// ordinal in ascending order, flattened into a single array.
    ///
    /// # Errors
    /// Throws if the locations cannot be copied.
    #[wasm_bindgen(getter)]
    pub fn locations(&self) -> Result<Vec<u64>, JsValue> {
        Memory::new(&mut Resident)
            .try_map(
                self.selection.plan.locations.as_flattened().iter().copied(),
                |coordinate, _| Ok::<_, StorageError>(coordinate),
            )
            .map_err(|error| native_diagnostic_to_js(error.into()))
    }

    /// Effective identifier of the verified index, when present.
    ///
    /// # Errors
    /// Throws if the identifier cannot be copied.
    #[wasm_bindgen(getter, js_name = indexId)]
    pub fn index_id(&self) -> Result<Option<Vec<u8>>, JsValue> {
        self.selection
            .plan
            .index_id
            .as_ref()
            .map(copy_identifier)
            .transpose()
    }

    /// First authorized signer covering the ordinary prefix, when present.
    ///
    /// # Errors
    /// Throws if the identifier cannot be copied.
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

fn capture_error(error: ByteCaptureError, limits: NativeReadLimits) -> JsValue {
    match error {
        ByteCaptureError::Host(error) => error,
        ByteCaptureError::Length => coded_type_error(
            "GTS input byte length exceeds the portable unsigned range",
            "gts-source-input-length",
        ),
        ByteCaptureError::Limit { actual, .. } => {
            gts_error_to_js(GtsReadLimitError::input(actual, limits))
        }
        ByteCaptureError::Storage(error) => native_diagnostic_to_js(error.into()),
    }
}

/// Read an immutable image and select a binding or typed value source index.
/// The caller authenticates the audience. Missing evidence yields a full
/// scan. Check matching records and residuals at any selected locations.
/// The key columns have the layout accepted by `selectGtsSummaries`.
///
/// # Errors
/// Throws for invalid host arguments, native read or allocation refusals.
#[wasm_bindgen(js_name = selectGtsSourceIndex)]
#[expect(
    clippy::too_many_arguments,
    reason = "the typed ABI carries an index coordinate, two probe limits and the key table"
)]
pub fn select_gts_source_index(
    #[wasm_bindgen(unchecked_param_type = "Uint8Array")] data: &JsValue,
    audience: &[u8],
    #[wasm_bindgen(unchecked_param_type = "bigint")] segment: &JsValue,
    #[wasm_bindgen(unchecked_param_type = "bigint")] position: &JsValue,
    probe: &GtsSourceProbe,
    read_limits: &GtsReadLimits,
    #[wasm_bindgen(unchecked_param_type = "bigint")] payload_limit: &JsValue,
    #[wasm_bindgen(unchecked_param_type = "bigint")] location_limit: &JsValue,
    held_key_ids: &[u8],
    held_algorithms: &[u8],
    held_public_keys: &[u8],
    held_public_key_lengths: &[u32],
    trusted_key_ids: &[u8],
) -> Result<GtsSourceIndexPlan, JsValue> {
    let request = SourceIndexRequest {
        segment: bigint(segment)?,
        position: bigint(position)?,
        probe: probe.native(),
        payload_limit: bigint(payload_limit)?,
        location_limit: bigint(location_limit)?,
    };
    let limits = read_limits.inner;
    let data = CapturedBytes::capture(data, limits.encoded_input_bytes)
        .map_err(|error| capture_error(error, limits))?;
    let signatures = signature_inputs(
        held_key_ids,
        held_algorithms,
        held_public_keys,
        held_public_key_lengths,
        trusted_key_ids,
    )?;
    select_source_index(
        &data.bytes,
        authenticated_gts_read_limits_v1(limits),
        &signatures,
        None,
        audience,
        request,
    )
    .map(|selection| GtsSourceIndexPlan { selection })
    .map_err(gts_error_to_js)
}
