// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Exact synchronous range reads through the JavaScript host.

use crate::dataset::GtsReadLimits;
use crate::gts_sources::bigint;
use crate::gts_summary::{gts_error_to_js, signature_inputs};
use crate::host::{
    ByteCaptureError, ByteView, CapturedBytes, owned_bytes, reflect_get, reflect_set,
};
use purrdf::gts::authenticated_gts_read_limits_v1;
use purrdf::gts::reader::GtsReadLimitError;
use purrdf::gts::v2::state::{
    Bank, Charges, Disclosure, Error, Membership, Meter, PageGrant, RangePin, Resource,
    host::{
        Callbacks, MAX_PROOF_BYTES, Query, ReceiptEvidence, ReceiptScope, SecretArray, Trusted,
        Verified,
    },
};
use purrdf::model::layout::Value;
use wasm_bindgen::prelude::*;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace=Array,js_name=of,catch)]
    fn new_array() -> Result<JsValue, JsValue>;
    #[wasm_bindgen(js_namespace=Object,js_name=create,catch)]
    fn create_record(prototype: &JsValue) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(js_name=Object)]
    type Host;
    #[wasm_bindgen(method,catch,js_name=authorize)]
    fn check(
        this: &Host,
        decision: JsValue,
        audience: JsValue,
        identity: JsValue,
        length: u64,
        validator: JsValue,
        kind: &str,
        position: u64,
        index: Option<u64>,
    ) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(method,catch,js_name=fetch)]
    fn get_range(
        this: &Host,
        identity: JsValue,
        length: u64,
        validator: JsValue,
        at: u64,
        count: u64,
    ) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(method,catch,js_name=key)]
    fn get_key(this: &Host, name: JsValue) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(method,catch,js_name=remaining)]
    fn left(this: &Host) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(method,catch,js_name=opening)]
    fn reserve(this: &Host) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(method,catch,js_name=verified)]
    fn refund(this: &Host, token: u64) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(method,catch,js_name=report)]
    fn signal(this: &Host, count: Option<u64>, lost: Option<u8>) -> Result<JsValue, JsValue>;
}

fn capture_error(error: ByteCaptureError) -> JsValue {
    match error {
        ByteCaptureError::Host(error) => error,
        ByteCaptureError::Storage(error) => crate::operation::native_diagnostic_to_js(error.into()),
        ByteCaptureError::Length => gts_error_to_js(Error::Overflow),
        ByteCaptureError::Limit { actual, .. } => gts_error_to_js(Error::Capacity {
            resource: Resource::Input,
            requested: actual as u64,
        }),
    }
}

fn exact(value: &JsValue, output: &mut [u8]) -> Result<bool, JsValue> {
    let view = ByteView::capture(value).map_err(capture_error)?;
    if view.length < output.len() {
        return Ok(false);
    }
    if view.length != output.len() {
        return Err(JsError::new("excess bytes for state operand").into());
    }
    view.copy_into(output)?;
    Ok(true)
}

fn identifier(record: &JsValue, name: &str) -> Result<[u8; 32], JsValue> {
    let mut id = [0; 32];
    if !exact(&reflect_get(record, name)?, &mut id)? {
        return Err(JsError::new("short state identifier").into());
    }
    Ok(id)
}

fn optional(value: &JsValue) -> Result<Option<u64>, JsValue> {
    if value.is_null() || value.is_undefined() {
        Ok(None)
    } else {
        bigint(value).map(Some)
    }
}

fn acknowledged(value: &JsValue) -> Result<(), JsValue> {
    if !value.is_undefined() {
        return Err(JsError::new("synchronous custody callback must return undefined").into());
    }
    Ok(())
}

impl Callbacks for Host {
    type Exception = JsValue;
    fn authorize(&self, grant: &PageGrant, scope: Disclosure) -> Result<bool, JsValue> {
        let (kind, position, index) = scope.operands();
        self.check(
            owned_bytes(&grant.decision.head.identifier)?,
            owned_bytes(&grant.audience)?,
            owned_bytes(&grant.file.identity)?,
            grant.file.length,
            owned_bytes(&grant.file.validator)?,
            kind,
            position,
            index,
        )?
        .as_bool()
        .ok_or_else(|| JsError::new("authorize must return a boolean").into())
    }
    fn fetch(
        &self,
        pin: RangePin,
        at: u64,
        output: &mut [u8],
    ) -> Result<Option<RangePin>, JsValue> {
        let response = self.get_range(
            owned_bytes(&pin.identity)?,
            pin.length,
            owned_bytes(&pin.validator)?,
            at,
            output.len() as u64,
        )?;
        if response.is_null() {
            return Ok(None);
        }
        let observed = RangePin {
            identity: identifier(&response, "identity")?,
            length: bigint(&reflect_get(&response, "length")?)?,
            validator: identifier(&response, "validator")?,
        };
        if observed == pin && !exact(&reflect_get(&response, "data")?, output)? {
            return Ok(None);
        }
        Ok(Some(observed))
    }
    fn key(&self, name: [u8; 32]) -> Result<Option<SecretArray<u8, 32>>, JsValue> {
        let value = self.get_key(owned_bytes(&name)?)?;
        if value.is_null() {
            return Ok(None);
        }
        let mut key = SecretArray::new([0; 32]);
        if !exact(&value, &mut key[..])? {
            return Err(JsError::new("short epoch key").into());
        }
        Ok(Some(key))
    }
    fn remaining(&self) -> Result<Option<u64>, JsValue> {
        optional(&self.left()?)
    }
    fn opening(&self) -> Result<Option<u64>, JsValue> {
        optional(&self.reserve()?)
    }
    fn verified(&self, token: u64) -> Result<(), JsValue> {
        acknowledged(&self.refund(token)?)
    }
    fn report(&self, remaining: Option<u64>, lost: Option<Bank>) -> Result<(), JsValue> {
        acknowledged(&self.signal(remaining, lost.map(|bank| bank as u8))?)
    }
}

fn set(record: &JsValue, key: &str, value: &JsValue) -> Result<(), JsValue> {
    if !reflect_set(record, &JsValue::from_str(key), value)? {
        return Err(JsError::new("cannot attach working state evidence").into());
    }
    Ok(())
}

fn result_record(result: Verified<'_>) -> Result<JsValue, JsValue> {
    let out = create_record(&JsValue::NULL)?;
    match result {
        Verified::Page(page) => {
            set(&out, "decision", &owned_bytes(&page.decision)?)?;
            set(&out, "coordinate", &JsValue::from(page.coordinate as u64))?;
            set(&out, "bank", &JsValue::from(page.selected.bank as u64))?;
            set(&out, "generation", &JsValue::from(page.selected.generation))?;
            set(&out, "identifier", &owned_bytes(&page.selected.identifier)?)?;
            set(&out, "data", &owned_bytes(page.bytes())?)?;
        }
        Verified::Proof(bytes) => set(&out, "proof", &owned_bytes(bytes)?)?,
        Verified::Field(value) => {
            let presented = match value {
                None => JsValue::NULL,
                Some(Value::Boolean(v)) => JsValue::from(v),
                Some(Value::Unsigned(v) | Value::Reference(v) | Value::Enum(v)) => JsValue::from(v),
                Some(Value::Signed(v)) => JsValue::from(v),
                Some(Value::Scaled(v)) => JsValue::from(v),
                Some(Value::Bytes(v)) => owned_bytes(v)?,
                Some(_) => return Err(gts_error_to_js(Error::Unsupported)),
            };
            set(&out, "value", &presented)?;
        }
    }
    Ok(out)
}

// The host owns the originals. Wipe every private copy on return,
// including a refusal during capture of another operand.
struct PrivateBytes(CapturedBytes);

impl Drop for PrivateBytes {
    fn drop(&mut self) {
        purrdf_hash::wipe_secret(&mut self.0.bytes);
    }
}

fn capture_proof(value: &JsValue) -> Result<Option<PrivateBytes>, JsValue> {
    if value.is_null() || value.is_undefined() {
        return Ok(None);
    }
    let view = ByteView::capture(value).map_err(capture_error)?;
    if view.length > MAX_PROOF_BYTES {
        return Err(gts_error_to_js(Error::Invalid));
    }
    view.copy(MAX_PROOF_BYTES)
        .map(PrivateBytes)
        .map(Some)
        .map_err(capture_error)
}

/// Read a pinned page or field, or produce a proof under an independent
/// full recovery grant. Keep the callbacks inside the trusted verifier.
/// Supply ten BigInt ceilings in meter order.
///
/// # Errors
/// Throw on invalid arguments, callback exceptions, failed grants or
/// native state refusals. Preserve the accepted charges with the result.
#[wasm_bindgen(js_name=accessGtsState)]
#[expect(
    clippy::too_many_arguments,
    reason = "the host supplies distinct pins, proof methods and two sets of read limits"
)]
pub fn access_gts_state(
    prefix: &JsValue,
    trusted: &JsValue,
    host: &JsValue,
    operation: &str,
    position: &JsValue,
    read_limits: &GtsReadLimits,
    limits: &JsValue,
    index: &JsValue,
    proof: &JsValue,
    presence: &JsValue,
) -> Result<JsValue, JsValue> {
    let mut meter = Meter::new(Charges::default());
    let mut exception = None;
    let result = (|| {
        if trusted.is_null() || trusted.is_undefined() {
            return Err(gts_error_to_js(Error::Untrusted));
        }
        let pins = Trusted::capture(
            |name| identifier(trusted, name),
            |name| bigint(&reflect_get(trusted, name)?),
            || gts_error_to_js(Error::Invalid),
        )?;
        let budget = budget(limits)?;
        let view = ByteView::capture(prefix).map_err(capture_error)?;
        if view.length > read_limits.inner.encoded_input_bytes {
            return Err(gts_error_to_js(GtsReadLimitError::input(
                view.length,
                read_limits.inner,
            )));
        }
        let proof = capture_proof(proof)?;
        let method = proof.as_ref().map(|p| p.0.bytes.as_slice());
        let presence_bytes;
        let other = if presence == "directory" {
            Some(Membership::Directory)
        } else {
            presence_bytes = capture_proof(presence)?;
            presence_bytes
                .as_ref()
                .map(|p| Membership::Compact(&p.0.bytes))
        };
        let query = Query::parse(
            operation,
            bigint(position)?,
            optional(index)?,
            method,
            other,
        )
        .map_err(gts_error_to_js)?;
        let max = usize::try_from(budget[Resource::Input]).unwrap_or(usize::MAX);
        let data = PrivateBytes(view.copy(max).map_err(capture_error)?);
        meter = Meter::new(budget);
        pins.execute(
            &data.0.bytes,
            authenticated_gts_read_limits_v1(read_limits.inner),
            query,
            host.unchecked_ref::<Host>(),
            &mut meter,
            &mut exception,
            result_record,
        )
        .map_err(gts_error_to_js)?
    })();
    charged(result, &meter, exception)
}

fn budget(limits: &JsValue) -> Result<Charges, JsValue> {
    let mut budget = Charges::default();
    if reflect_get(limits, "length")?.as_f64() != Some(10.0) {
        return Err(JsError::new("ten working state limits required").into());
    }
    for (i, amount) in budget.values.iter_mut().enumerate() {
        *amount = bigint(&reflect_get(limits, &i.to_string())?)?;
    }

    Ok(budget)
}

fn charged(
    result: Result<JsValue, JsValue>,
    meter: &Meter,
    exception: Option<JsValue>,
) -> Result<JsValue, JsValue> {
    let charges = new_array()?;
    for (i, amount) in meter.charges().values.into_iter().enumerate() {
        set(&charges, &i.to_string(), &JsValue::from(amount))?;
    }
    match result {
        Ok(out) => {
            set(&out, "charges", &charges)?;
            Ok(out)
        }
        Err(refusal) => {
            // A host getter may throw a primitive or a frozen object. Keep
            // writable native errors intact and wrap other thrown values.
            if refusal.is_object() && set(&refusal, "charges", &charges).is_ok() {
                if let Some(cause) = exception {
                    set(&refusal, "hostCause", &cause)?;
                }
                return Err(refusal);
            }
            let error = JsValue::from(JsError::new("working state host error"));
            set(&error, "charges", &charges)?;
            set(&error, "hostCause", exception.as_ref().unwrap_or(&refusal))?;
            Err(error)
        }
    }
}

// Encoding lone UTF-16 surrogates as U+FFFD would conflate distinct policy labels.
fn receipt_purpose(value: &JsValue) -> Result<String, JsValue> {
    value
        .as_string()
        .filter(|decoded| JsValue::from_str(decoded) == *value)
        .ok_or_else(|| JsError::new("receipt purpose requires a well-formed Unicode string").into())
}

/// Verify a receipt under independent signer, grant and witness inputs.
/// Keep the complete original objects inside the protected host.
///
/// # Errors
/// Throw on malformed input, insufficient limits or unavailable content.
/// Evidence disagreements return separate judgments with metered work.
#[wasm_bindgen(js_name=verifyGtsReceipt)]
#[expect(
    clippy::too_many_arguments,
    reason = "the original inputs, independent policy and P6 key columns have separate owners"
)]
pub fn verify_gts_receipt(
    prefix: &JsValue,
    carrier: &JsValue,
    request: &JsValue,
    image: &JsValue,
    manifest: &JsValue,
    trusted: &JsValue,
    purpose: &JsValue,
    read_limits: &GtsReadLimits,
    limits: &JsValue,
    held_key_ids: &[u8],
    held_algorithms: &[u8],
    held_public_keys: &[u8],
    held_public_key_lengths: &[u32],
    trusted_key_ids: &[u8],
) -> Result<JsValue, JsValue> {
    let mut meter = Meter::new(Charges::default());
    let result = (|| {
        if trusted.is_null() || trusted.is_undefined() {
            return Err(gts_error_to_js(Error::Untrusted));
        }
        let flag = |name: &str| -> Result<bool, JsValue> {
            reflect_get(trusted, name)?
                .as_bool()
                .ok_or_else(|| JsError::new("receipt flags require booleans").into())
        };
        let purpose = receipt_purpose(purpose)?;
        let grant_purpose = if flag("grant")? {
            Some(receipt_purpose(&reflect_get(trusted, "grant_purpose")?)?)
        } else {
            None
        };
        let scope = ReceiptScope::capture(
            &purpose,
            grant_purpose.as_deref(),
            |name| identifier(trusted, name),
            |name| bigint(&reflect_get(trusted, name)?),
            |name| bigint(&reflect_get(trusted, name)?),
            flag,
        )?;
        let budget = budget(limits)?;
        meter = Meter::new(budget);
        let capture = |value: &JsValue, file: bool| -> Result<ByteView, JsValue> {
            let view = ByteView::capture(value).map_err(capture_error)?;
            if file && view.length > read_limits.inner.encoded_input_bytes {
                return Err(gts_error_to_js(GtsReadLimitError::input(
                    view.length,
                    read_limits.inner,
                )));
            }
            Ok(view)
        };
        let views = [
            capture(prefix, true)?,
            capture(carrier, true)?,
            capture(request, false)?,
            capture(image, false)?,
            capture(manifest, false)?,
        ];
        ReceiptEvidence::check_lengths(views.each_ref().map(|v| v.length), &meter)
            .map_err(gts_error_to_js)?;
        let [prefix, carrier, request, image, manifest] = views;
        let copy = |view: ByteView| {
            let length = view.length;
            view.copy(length).map(PrivateBytes).map_err(capture_error)
        };
        let prefix = copy(prefix)?;
        let carrier = copy(carrier)?;
        let request = copy(request)?;
        let image = copy(image)?;
        let manifest = copy(manifest)?;
        let evidence = ReceiptEvidence {
            prefix: &prefix.0.bytes,
            carrier: &carrier.0.bytes,
            request: &request.0.bytes,
            image: &image.0.bytes,
            manifest: &manifest.0.bytes,
        };
        let keys = signature_inputs(
            held_key_ids,
            held_algorithms,
            held_public_keys,
            held_public_key_lengths,
            trusted_key_ids,
        )?;
        let report = scope
            .verify(
                evidence,
                authenticated_gts_read_limits_v1(read_limits.inner),
                &keys,
                &mut meter,
            )
            .map_err(gts_error_to_js)?;
        let out = create_record(&JsValue::NULL)?;
        for (name, judgment) in report.judgments() {
            set(&out, name, &JsValue::from_str(judgment))?;
        }
        Ok(out)
    })();
    charged(result, &meter, None)
}
