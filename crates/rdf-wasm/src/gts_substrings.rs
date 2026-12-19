// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use purrdf::gts::v2::{SubstringTarget, ValueName};
use purrdf::gts::{
    GtsSubstringBatchLimits, GtsSubstringRequest, GtsSubstringResult,
    probe_gts_substrings as search_batch,
};
use purrdf_lex::allocation::{Memory, Resident, StorageError, string_with_reserve};
use wasm_bindgen::prelude::*;

use crate::dataset::GtsReadLimits;
use crate::gts_summary::{copy_identifier, gts_error_to_js, signature_inputs};
use crate::operation::native_diagnostic_to_js;

/// The plan, exact coverage and match offsets for one GTS substring request.
#[wasm_bindgen]
#[derive(Debug)]
pub struct GtsSubstringPlan {
    result: GtsSubstringResult,
}

#[wasm_bindgen]
impl GtsSubstringPlan {
    /// File-relative segment ordinal of the requested occurrence.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn segment(&self) -> u64 {
        self.result.search.plan.target.segment
    }

    /// Ordinary frame position within the requested segment.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn position(&self) -> u64 {
        self.result.search.plan.target.position
    }

    /// Member position, when the request names a member.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn member(&self) -> Option<u64> {
        self.result.search.plan.target.member
    }

    /// Unit-domain digest from the requested occurrence.
    /// # Errors
    /// Throws the allocator's refusal if the digest cannot be copied.
    #[wasm_bindgen(getter, js_name = targetDigest)]
    pub fn target_digest(&self) -> Result<Vec<u8>, JsValue> {
        copy_identifier(&self.result.search.plan.target.name.digest)
    }

    /// Decoded byte length from the requested occurrence.
    #[wasm_bindgen(getter, js_name = targetLength)]
    #[must_use]
    pub fn target_length(&self) -> u64 {
        self.result.search.plan.target.name.length
    }

    /// Native probe decision: unknown, possible or exclude.
    /// # Errors
    /// Throws the allocator's refusal if the label cannot be copied.
    #[wasm_bindgen(getter)]
    pub fn decision(&self) -> Result<String, JsValue> {
        string_with_reserve(self.result.decision(), String::try_reserve_exact)
            .map_err(gts_error_to_js)
    }

    /// Effective identifier of the verified index, when applicable.
    /// # Errors
    /// Throws the allocator's refusal if the identifier cannot be copied.
    #[wasm_bindgen(getter, js_name = indexId)]
    pub fn index_id(&self) -> Result<Option<Vec<u8>>, JsValue> {
        self.result
            .search
            .plan
            .index_id
            .as_ref()
            .map(copy_identifier)
            .transpose()
    }

    /// First signer authorizing exclusion, when present.
    /// # Errors
    /// Throws the allocator's refusal if the identifier cannot be copied.
    #[wasm_bindgen(getter)]
    pub fn signer(&self) -> Result<Option<Vec<u8>>, JsValue> {
        self.result
            .search
            .plan
            .signer
            .as_ref()
            .map(copy_identifier)
            .transpose()
    }

    /// Exact coverage: excluded, scanned or incomplete.
    /// # Errors
    /// Throws the allocator's refusal if the label cannot be copied.
    #[wasm_bindgen(getter)]
    pub fn coverage(&self) -> Result<String, JsValue> {
        string_with_reserve(self.result.coverage(), String::try_reserve_exact)
            .map_err(gts_error_to_js)
    }

    /// Decoded bytes supplied during the query.
    #[wasm_bindgen(getter, js_name = bodyBytes)]
    #[must_use]
    pub fn body_bytes(&self) -> u64 {
        self.result.body_bytes()
    }

    /// Return an independently owned array of the exact decoded byte offsets.
    /// # Errors
    /// Throws the allocator's refusal if the offsets cannot be copied.
    #[wasm_bindgen(getter)]
    pub fn matches(&self) -> Result<Vec<u64>, JsValue> {
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        memory
            .try_map(self.result.matches.iter().copied(), |offset, _| {
                Ok::<_, StorageError>(offset)
            })
            .map_err(|cause| native_diagnostic_to_js(cause.into()))
    }
}

/// Probe a batch against one GTS image, using the supplied audience, read
/// limits and signature keys. Returns one result per request in input order.
///
/// `coordinates` groups segment, position, member, decoded length and probe
/// limit into five unsigned 64-bit columns per request. Set `memberPresent`
/// to one for a verified blob or chunk member of a clear pack and to zero for
/// a standalone blob or chunk frame. Digests are 32 bytes per request, and
/// literal lengths split the concatenated literal bytes. The held and trusted key columns
/// use the same layout as `selectGtsSummaries`.
///
/// # Errors
/// Invalid column or ceiling representations throw. The request ceiling
/// is checked before collecting rows or keys in Rust. A native read or
/// batch limit refusal throws with its diagnostic.
#[wasm_bindgen(js_name = probeGtsSubstrings)]
#[allow(
    clippy::too_many_arguments,
    reason = "the flat typed arrays carry a batch without inspecting JS objects"
)]
pub fn probe_gts_substrings(
    bytes: &[u8],
    audience: &[u8],
    coordinates: &[u64],
    member_present: &[u8],
    target_digests: &[u8],
    literal_lengths: &[u32],
    literals: &[u8],
    read_limits: &GtsReadLimits,
    #[wasm_bindgen(unchecked_param_type = "bigint")] max_requests: JsValue,
    #[wasm_bindgen(unchecked_param_type = "bigint")] max_matches: JsValue,
    held_key_ids: &[u8],
    held_algorithms: &[u8],
    held_public_keys: &[u8],
    held_public_key_lengths: &[u32],
    trusted_key_ids: &[u8],
) -> Result<Vec<GtsSubstringPlan>, JsValue> {
    let batch_limits = GtsSubstringBatchLimits {
        max_requests: batch_ceiling(
            max_requests,
            "maxRequests must be a bigint",
            "maxRequests exceeds the host result range",
        )?,
        max_matches: batch_ceiling(
            max_matches,
            "maxMatches must be a bigint",
            "maxMatches exceeds the host result range",
        )?,
    };
    let (coordinates, coordinate_tail) = coordinates.as_chunks::<5>();
    let (digests, digest_tail) = target_digests.as_chunks::<32>();
    let count = coordinates.len();
    if !coordinate_tail.is_empty()
        || !digest_tail.is_empty()
        || digests.len() != count
        || member_present.len() != count
        || literal_lengths.len() != count
    {
        return Err(JsError::new("the substring request columns disagree in length").into());
    }
    batch_limits
        .admit_requests(count)
        .map_err(native_diagnostic_to_js)?;
    let signatures = signature_inputs(
        held_key_ids,
        held_algorithms,
        held_public_keys,
        held_public_key_lengths,
        trusted_key_ids,
    )?;
    let mut remaining = literals;
    let mut resident = Resident;
    let mut memory = Memory::new(&mut resident);
    let mut batch = Vec::new();
    memory
        .reserve(&mut batch, count)
        .map_err(|cause| native_diagnostic_to_js(cause.into()))?;
    for (
        ((&[segment, position, member, length, probe_limit], &member_flag), &digest),
        &literal_length,
    ) in coordinates
        .iter()
        .zip(member_present)
        .zip(digests)
        .zip(literal_lengths)
    {
        let member = match member_flag {
            0 => None,
            1 => Some(member),
            _ => return Err(JsError::new("substring member flags must be 0 or 1").into()),
        };
        let (literal, rest) = remaining
            .split_at_checked(literal_length as usize)
            .ok_or_else(|| {
                JsError::new("the substring literal lengths exceed the literal bytes")
            })?;
        remaining = rest;
        batch.push(GtsSubstringRequest {
            target: SubstringTarget {
                segment,
                position,
                member,
                name: ValueName { digest, length },
            },
            literal,
            probe_limit,
        });
    }
    if !remaining.is_empty() {
        return Err(JsError::new("the substring literal lengths leave unused bytes").into());
    }
    let results = search_batch(
        bytes,
        audience,
        &batch,
        read_limits.inner,
        &signatures,
        batch_limits,
    )
    .map_err(native_diagnostic_to_js)?;
    memory
        .try_map(results, |result, _| {
            Ok::<_, StorageError>(GtsSubstringPlan { result })
        })
        .map_err(|cause| native_diagnostic_to_js(cause.into()))
}

fn batch_ceiling(value: JsValue, invalid: &str, outside: &str) -> Result<usize, JsValue> {
    if !value.is_bigint() {
        return Err(JsError::new(invalid).into());
    }
    u64::try_from(value)
        .ok()
        .and_then(|count| usize::try_from(count).ok())
        .ok_or_else(|| JsError::new(outside).into())
}
