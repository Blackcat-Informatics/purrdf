// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use purrdf::gts::v2::{SubstringPlan, SubstringProbe, SubstringTarget, ValueName};
use purrdf::gts::{
    GtsJoinedSubstringRequest, GtsJoinedSubstringResult as JoinedSubstringResult,
    GtsSubstringBatchLimits, GtsSubstringRequest, GtsSubstringResult,
    admit_gts_joined_substring_occurrences, admit_gts_substring_input, admit_gts_substring_probes,
    probe_gts_substring_plans as probe_plan_batch, probe_gts_substrings as search_batch,
    search_gts_joined_substrings as search_joined_batch,
};
use purrdf_lex::allocation::{Memory, Resident, StorageError, string_with_reserve};
use wasm_bindgen::prelude::*;

use crate::dataset::GtsReadLimits;
use crate::gts_summary::{copy_identifier, gts_error_to_js, signature_inputs};
use crate::operation::native_diagnostic_to_js;

/// Run SPARQL with binding, byte-offset, statement and definition predicates.
/// The key columns and audience follow the substring search contract.
///
/// # Errors
/// Throws on a transfer, read, search, query or result encoding failure.
#[wasm_bindgen(js_name = queryGtsAttachments)]
#[expect(
    clippy::too_many_arguments,
    clippy::needless_pass_by_value,
    reason = "the typed ABI takes an owned optional IRI alongside the query and trust columns"
)]
pub fn query_gts_attachments(
    #[wasm_bindgen(unchecked_param_type = "Uint8Array")] data: &JsValue,
    audience: &[u8],
    query: &str,
    binding_iri: &str,
    indexed: bool,
    read_limits: &GtsReadLimits,
    hit_iri: Option<String>,
    #[wasm_bindgen(unchecked_param_type = "Uint8Array")] literal: &JsValue,
    #[wasm_bindgen(unchecked_param_type = "bigint")] probe_limit: &JsValue,
    held_key_ids: &[u8],
    held_algorithms: &[u8],
    held_public_keys: &[u8],
    held_public_key_lengths: &[u32],
    trusted_key_ids: &[u8],
    occurrence_iri: Option<String>,
    count_iri: Option<String>,
    statement: Option<crate::gts_sources::GtsStatementPattern>,
    binding_digest: Option<Vec<u8>>,
    dictionary_iri: Option<String>,
    definition: Option<crate::gts_sources::GtsSourceProbe>,
    values_iri: Option<String>,
    range: Option<crate::gts_sources::GtsSourceProbe>,
    governors: Option<crate::query::GtsQueryGovernors>,
) -> Result<String, JsValue> {
    use crate::gts_sources::{bigint, capture_error};
    use crate::host::{ByteCaptureError, CapturedBytes};
    let limits = read_limits.inner;
    let probe_limit = bigint(probe_limit)?;
    let signatures = signature_inputs(
        held_key_ids,
        held_algorithms,
        held_public_keys,
        held_public_key_lengths,
        trusted_key_ids,
    )?;
    let literal =
        CapturedBytes::capture(literal, limits.total_decoded_bytes).map_err(
            |error| match error {
                ByteCaptureError::Limit { .. } => {
                    JsError::new("attachment literal exceeds the decoded byte limit").into()
                }
                other => capture_error(other, limits),
            },
        )?;
    let search = hit_iri.as_deref().map(|iri| purrdf::gts::AttachmentSearch {
        iri,
        literal: &literal.bytes,
        probe_limit,
        max_bytes: limits.total_decoded_bytes,
        max_matches: limits.rows,
    });
    let input = CapturedBytes::capture(data, limits.encoded_input_bytes)
        .map_err(|cause| capture_error(cause, limits))?;
    let terms;
    let statements = match (
        occurrence_iri.as_deref(),
        count_iri.as_deref(),
        statement.as_ref(),
    ) {
        (None, None, None) => None,
        (Some(occurrence_iri), Some(count_iri), Some(statement)) => {
            terms = statement.operands()?;
            Some(purrdf::gts::StatementRelations {
                occurrence_iri,
                count_iri,
                operands: terms.fold(),
                pattern: statement.pattern(),
                payload_limit: limits.total_decoded_bytes as u64,
                location_limit: limits.rows as u64,
            })
        }
        _ => {
            return Err(
                JsError::new("supply both statement predicates and a pattern together").into(),
            );
        }
    };
    let binding = binding_digest
        .as_deref()
        .map(crate::gts_sources::identifier32)
        .transpose()?
        .map(|digest| purrdf::gts::v2::BindingQuery {
            digest,
            payload_limit: limits.total_decoded_bytes as u64,
            location_limit: limits.rows as u64,
        });
    let operands;
    let dictionary = match (dictionary_iri.as_deref(), definition.as_ref()) {
        (None, None) => None,
        (Some(iri), Some(probe)) => {
            let term;
            (operands, term) = probe.dictionary_term()?;
            Some((iri, operands.fold(), term))
        }
        _ => return Err(JsError::new("supply a dictionary predicate and probe together").into()),
    };
    let values = match (values_iri.as_deref(), range.as_ref()) {
        (None, None) => None,
        (Some(iri), Some(probe)) => Some((iri, probe.value_range()?)),
        _ => return Err(JsError::new("supply a value predicate and range together").into()),
    };
    let relations = purrdf::gts::AttachmentRelations {
        binding_iri,
        binding,
        search,
        statements,
        dictionary,
        values,
        indexed,
    };
    if let Some(crate::query::GtsQueryGovernors(governors)) = governors {
        let answer = purrdf::gts::query_gts_attachments_governed(
            &input.bytes,
            audience,
            limits,
            &signatures,
            relations,
            query,
            &governors,
        )
        .map_err(native_diagnostic_to_js)?;
        return crate::operation::native_json(&answer).map_err(gts_error_to_js);
    }
    let answer = purrdf::gts::query_gts_attachments(
        &input.bytes,
        audience,
        limits,
        &signatures,
        relations,
        query,
    )
    .map_err(native_diagnostic_to_js)?;
    crate::operation::native_json(&answer).map_err(gts_error_to_js)
}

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

/// Ordered probe evidence for one requested GTS occurrence.
#[wasm_bindgen]
#[derive(Debug)]
pub struct GtsSubstringDecision {
    plan: SubstringPlan,
}

#[wasm_bindgen]
impl GtsSubstringDecision {
    /// File-relative segment ordinal of the requested occurrence.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn segment(&self) -> u64 {
        self.plan.target.segment
    }

    /// Ordinary frame position within the requested segment.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn position(&self) -> u64 {
        self.plan.target.position
    }

    /// Member position, when the request names a member.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn member(&self) -> Option<u64> {
        self.plan.target.member
    }

    /// Unit-domain digest from the requested occurrence.
    /// # Errors
    /// Throws the allocator's refusal if the digest cannot be copied.
    #[wasm_bindgen(getter, js_name = targetDigest)]
    pub fn target_digest(&self) -> Result<Vec<u8>, JsValue> {
        copy_identifier(&self.plan.target.name.digest)
    }

    /// Decoded byte length from the requested occurrence.
    #[wasm_bindgen(getter, js_name = targetLength)]
    #[must_use]
    pub fn target_length(&self) -> u64 {
        self.plan.target.name.length
    }

    /// Probe decision, one of unknown, possible or exclude.
    /// # Errors
    /// Throws the allocator's refusal if the label cannot be copied.
    #[wasm_bindgen(getter)]
    pub fn decision(&self) -> Result<String, JsValue> {
        string_with_reserve(self.plan.decision.as_str(), String::try_reserve_exact)
            .map_err(gts_error_to_js)
    }

    /// Effective identifier of the verified index, when applicable.
    /// # Errors
    /// Throws the allocator's refusal if the identifier cannot be copied.
    #[wasm_bindgen(getter, js_name = indexId)]
    pub fn index_id(&self) -> Result<Option<Vec<u8>>, JsValue> {
        self.plan.index_id.as_ref().map(copy_identifier).transpose()
    }

    /// First signer authorizing exclusion, when present.
    /// # Errors
    /// Throws the allocator's refusal if the identifier cannot be copied.
    #[wasm_bindgen(getter)]
    pub fn signer(&self) -> Result<Option<Vec<u8>>, JsValue> {
        self.plan.signer.as_ref().map(copy_identifier).transpose()
    }
}

/// Coverage and exact logical offsets for one joined GTS substring request.
#[wasm_bindgen]
#[derive(Debug)]
pub struct GtsJoinedSubstringResult {
    result: JoinedSubstringResult,
}

#[wasm_bindgen]
impl GtsJoinedSubstringResult {
    /// Exact coverage, either scanned or incomplete.
    /// # Errors
    /// Throws the allocator's refusal if the label cannot be copied.
    #[wasm_bindgen(getter)]
    pub fn coverage(&self) -> Result<String, JsValue> {
        let coverage = if self.result.scanned_bytes.is_some() {
            "scanned"
        } else {
            "incomplete"
        };
        string_with_reserve(coverage, String::try_reserve_exact).map_err(gts_error_to_js)
    }

    /// Bytes supplied to the exact matcher, or zero for incomplete coverage.
    #[wasm_bindgen(getter, js_name = bodyBytes)]
    #[must_use]
    pub fn body_bytes(&self) -> u128 {
        self.result.scanned_bytes.unwrap_or(0)
    }

    /// Return independently owned `BigInt` offsets in the caller's logical stream.
    /// # Errors
    /// Throws the allocator's refusal if the offsets cannot be copied.
    #[wasm_bindgen(getter, unchecked_return_type = "bigint[]")]
    pub fn matches(&self) -> Result<Vec<JsValue>, JsValue> {
        let mut resident = Resident;
        Memory::new(&mut resident)
            .try_map(self.result.matches.iter().copied(), |offset, _| {
                Ok::<_, StorageError>(JsValue::from(offset))
            })
            .map_err(|cause| native_diagnostic_to_js(cause.into()))
    }
}

/// Admit substring request dimensions and transfer before copying arrays.
///
/// Supply the lengths of the coordinate, member flag, digest byte and literal
/// length arrays, the image and literal byte counts, and their ceilings.
/// This check receives only counts and reads no array contents.
///
/// # Errors
/// Refuses invalid dimensions or an exceeded batch or transfer ceiling.
#[wasm_bindgen(js_name = admitGtsSubstringRequests)]
#[allow(
    clippy::too_many_arguments,
    reason = "the host supplies each column length and transfer ceiling before copying buffers"
)]
pub fn admit_gts_substring_requests(
    #[wasm_bindgen(unchecked_param_type = "bigint")] coordinates: JsValue,
    #[wasm_bindgen(unchecked_param_type = "bigint")] member_present: JsValue,
    #[wasm_bindgen(unchecked_param_type = "bigint")] target_digests: JsValue,
    #[wasm_bindgen(unchecked_param_type = "bigint")] literal_lengths: JsValue,
    #[wasm_bindgen(unchecked_param_type = "bigint")] max_requests: JsValue,
    #[wasm_bindgen(unchecked_param_type = "bigint")] max_matches: JsValue,
    #[wasm_bindgen(unchecked_param_type = "bigint")] encoded_bytes: JsValue,
    #[wasm_bindgen(unchecked_param_type = "bigint")] literal_bytes: JsValue,
    read_limits: &GtsReadLimits,
    #[wasm_bindgen(unchecked_param_type = "bigint")] max_literal_bytes: JsValue,
) -> Result<(), JsValue> {
    admit_request_columns(
        [
            request_column_length(coordinates)?,
            request_column_length(member_present)?,
            request_column_length(target_digests)?,
            request_column_length(literal_lengths)?,
        ],
        batch_limits(max_requests, max_matches)?,
    )?;
    admit_transfer(encoded_bytes, literal_bytes, read_limits, max_literal_bytes)
}

/// Admit joined substring column dimensions and transfer before copying arrays.
///
/// The five column counts describe coordinates, member flags, target digests,
/// occurrence counts per request, and literal lengths per request. Also
/// supply the encoded input and literal byte counts and their ceilings.
///
/// # Errors
/// Refuses invalid dimensions or an exceeded request, occurrence or transfer ceiling.
#[wasm_bindgen(js_name = admitGtsJoinedSubstringRequests)]
#[allow(
    clippy::too_many_arguments,
    reason = "the host supplies each column length and transfer ceiling before copying buffers"
)]
pub fn admit_gts_joined_substring_requests(
    #[wasm_bindgen(unchecked_param_type = "bigint")] coordinates: JsValue,
    #[wasm_bindgen(unchecked_param_type = "bigint")] member_present: JsValue,
    #[wasm_bindgen(unchecked_param_type = "bigint")] target_digests: JsValue,
    #[wasm_bindgen(unchecked_param_type = "bigint")] occurrence_counts: JsValue,
    #[wasm_bindgen(unchecked_param_type = "bigint")] literal_lengths: JsValue,
    #[wasm_bindgen(unchecked_param_type = "bigint")] max_requests: JsValue,
    #[wasm_bindgen(unchecked_param_type = "bigint")] max_matches: JsValue,
    #[wasm_bindgen(unchecked_param_type = "bigint")] encoded_bytes: JsValue,
    #[wasm_bindgen(unchecked_param_type = "bigint")] literal_bytes: JsValue,
    read_limits: &GtsReadLimits,
    #[wasm_bindgen(unchecked_param_type = "bigint")] max_literal_bytes: JsValue,
) -> Result<(), JsValue> {
    admit_joined_request_columns(
        [
            request_column_length(coordinates)?,
            request_column_length(member_present)?,
            request_column_length(target_digests)?,
            request_column_length(occurrence_counts)?,
            request_column_length(literal_lengths)?,
        ],
        batch_limits(max_requests, max_matches)?,
        read_limits,
    )?;
    admit_transfer(encoded_bytes, literal_bytes, read_limits, max_literal_bytes)
}

fn admit_transfer(
    encoded_bytes: JsValue,
    literal_bytes: JsValue,
    read_limits: &GtsReadLimits,
    max_literal_bytes: JsValue,
) -> Result<(), JsValue> {
    let encoded_bytes = batch_ceiling(
        encoded_bytes,
        "encoded byte count must be a bigint",
        "encoded byte count exceeds the host size range",
    )?;
    let literal_bytes = batch_ceiling(
        literal_bytes,
        "literal byte count must be a bigint",
        "literal byte count exceeds the host size range",
    )?;
    let limit = batch_ceiling(
        max_literal_bytes,
        "maxLiteralBytes must be a bigint",
        "maxLiteralBytes exceeds the host size range",
    )?;
    admit_gts_substring_input(encoded_bytes, read_limits.inner).map_err(native_diagnostic_to_js)?;
    if literal_bytes > limit {
        return Err(JsError::new("substring literal bytes exceed maxLiteralBytes").into());
    }
    Ok(())
}

/// Admit plan-only substring dimensions and transfer sizes.
///
/// # Errors
/// Refuses malformed column lengths, an invalid output ceiling, or a
/// request or transfer that exceeds its ceiling.
#[wasm_bindgen(js_name = admitGtsSubstringPlanRequests)]
#[allow(
    clippy::too_many_arguments,
    reason = "the host supplies each column length and transfer ceiling before copying buffers"
)]
pub fn admit_gts_substring_plan_requests(
    #[wasm_bindgen(unchecked_param_type = "bigint")] coordinates: JsValue,
    #[wasm_bindgen(unchecked_param_type = "bigint")] member_present: JsValue,
    #[wasm_bindgen(unchecked_param_type = "bigint")] target_digests: JsValue,
    #[wasm_bindgen(unchecked_param_type = "bigint")] output_limit: JsValue,
    #[wasm_bindgen(unchecked_param_type = "bigint")] encoded_bytes: JsValue,
    #[wasm_bindgen(unchecked_param_type = "bigint")] literal_bytes: JsValue,
    read_limits: &GtsReadLimits,
    #[wasm_bindgen(unchecked_param_type = "bigint")] max_literal_bytes: JsValue,
) -> Result<(), JsValue> {
    admit_plan_columns(
        request_column_length(coordinates)?,
        request_column_length(member_present)?,
        request_column_length(target_digests)?,
        read_limits,
    )?;
    plan_output_limit(output_limit)?;
    admit_transfer(encoded_bytes, literal_bytes, read_limits, max_literal_bytes)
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
/// Invalid column or ceiling representations throw. The package checks
/// column shape and transfer ceilings before copying arrays into WASM.
/// A native read or batch limit refusal throws with its diagnostic.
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
    let batch_limits = batch_limits(max_requests, max_matches)?;
    let count = admit_request_columns(
        [
            coordinates.len() as u64,
            member_present.len() as u64,
            target_digests.len() as u64,
            literal_lengths.len() as u64,
        ],
        batch_limits,
    )?;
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
    for (probe, &literal_length) in
        probe_rows(coordinates, member_present, target_digests).zip(literal_lengths)
    {
        let SubstringProbe {
            target,
            probe_limit,
        } = probe?;
        let literal = take_rows(
            &mut remaining,
            literal_length as usize,
            "the substring literal lengths exceed the literal bytes",
        )?;
        batch.push(GtsSubstringRequest {
            target,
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

/// Return ordered substring decisions for one literal and one immutable GTS read.
///
/// Coordinate rows share the five fields of `probeGtsSubstrings`.
/// The read item limit counts repeated entries. The output ceiling counts
/// P1 encoded decision records and accepts an exact fit.
///
/// # Errors
/// Throws for malformed columns, an invalid read, or an exceeded item or
/// output ceiling. A refusal yields no partial list.
#[wasm_bindgen(js_name = probeGtsSubstringPlans)]
#[allow(
    clippy::too_many_arguments,
    reason = "flat typed arrays carry ordered probes without inspecting JS objects"
)]
pub fn probe_gts_substring_plans(
    bytes: &[u8],
    audience: &[u8],
    coordinates: &[u64],
    member_present: &[u8],
    target_digests: &[u8],
    literal: &[u8],
    read_limits: &GtsReadLimits,
    #[wasm_bindgen(unchecked_param_type = "bigint")] output_limit: JsValue,
    held_key_ids: &[u8],
    held_algorithms: &[u8],
    held_public_keys: &[u8],
    held_public_key_lengths: &[u32],
    trusted_key_ids: &[u8],
) -> Result<Vec<GtsSubstringDecision>, JsValue> {
    let count = admit_plan_columns(
        coordinates.len() as u64,
        member_present.len() as u64,
        target_digests.len() as u64,
        read_limits,
    )?;
    let output_limit = plan_output_limit(output_limit)?;
    let signatures = signature_inputs(
        held_key_ids,
        held_algorithms,
        held_public_keys,
        held_public_key_lengths,
        trusted_key_ids,
    )?;
    let mut resident = Resident;
    let mut memory = Memory::new(&mut resident);
    let mut probes = Vec::new();
    memory
        .reserve(&mut probes, count)
        .map_err(|cause| native_diagnostic_to_js(cause.into()))?;
    for probe in probe_rows(coordinates, member_present, target_digests) {
        probes.push(probe?);
    }
    let plans = probe_plan_batch(
        bytes,
        audience,
        &probes,
        literal,
        read_limits.inner,
        &signatures,
        output_limit,
    )
    .map_err(native_diagnostic_to_js)?;
    memory
        .try_map(plans, |plan, _| {
            Ok::<_, StorageError>(GtsSubstringDecision { plan })
        })
        .map_err(|cause| native_diagnostic_to_js(cause.into()))
}

/// Search ordered streams of exact GTS occurrences on one immutable read.
///
/// Each group of four coordinates supplies the segment, position, member and
/// decoded length of one occurrence. The member flags and digests correspond
/// to those occurrences. The occurrence counts split these ordered rows into
/// requests, and the literal lengths split one literal byte array.
///
/// # Errors
/// Throws for invalid columns, an invalid read, or an exceeded batch limit.
/// The package checks transfer ceilings and dimensions before copying.
#[wasm_bindgen(js_name = searchGtsJoinedSubstrings)]
#[allow(
    clippy::too_many_arguments,
    reason = "flat typed arrays carry joined requests without inspecting JS objects"
)]
pub fn search_gts_joined_substrings(
    bytes: &[u8],
    audience: &[u8],
    coordinates: &[u64],
    member_present: &[u8],
    target_digests: &[u8],
    occurrence_counts: &[u32],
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
) -> Result<Vec<GtsJoinedSubstringResult>, JsValue> {
    let batch_limits = batch_limits(max_requests, max_matches)?;
    admit_joined_request_columns(
        [
            coordinates.len() as u64,
            member_present.len() as u64,
            target_digests.len() as u64,
            occurrence_counts.len() as u64,
            literal_lengths.len() as u64,
        ],
        batch_limits,
        read_limits,
    )?;
    let signatures = signature_inputs(
        held_key_ids,
        held_algorithms,
        held_public_keys,
        held_public_key_lengths,
        trusted_key_ids,
    )?;
    let mut resident = Resident;
    let mut memory = Memory::new(&mut resident);
    let coordinates = coordinates.as_chunks::<4>().0;
    let digests = target_digests.as_chunks::<32>().0;
    let mut targets = Vec::new();
    memory
        .reserve(&mut targets, coordinates.len())
        .map_err(|cause| native_diagnostic_to_js(cause.into()))?;
    for ((&row, &flag), &digest) in coordinates.iter().zip(member_present).zip(digests) {
        targets.push(substring_target(row, flag, digest)?);
    }
    let mut remaining_targets = targets.as_slice();
    let mut remaining_literals = literals;
    let mut batch = Vec::new();
    memory
        .reserve(&mut batch, occurrence_counts.len())
        .map_err(|cause| native_diagnostic_to_js(cause.into()))?;
    for (&count, &length) in occurrence_counts.iter().zip(literal_lengths) {
        let targets = take_rows(
            &mut remaining_targets,
            count as usize,
            "the joined substring occurrence counts exceed the target rows",
        )?;
        let literal = take_rows(
            &mut remaining_literals,
            length as usize,
            "the substring literal lengths exceed the literal bytes",
        )?;
        batch.push(GtsJoinedSubstringRequest { targets, literal });
    }
    if !remaining_targets.is_empty() {
        return Err(JsError::new(
            "the joined substring occurrence counts leave unused target rows",
        )
        .into());
    }
    if !remaining_literals.is_empty() {
        return Err(JsError::new("the substring literal lengths leave unused bytes").into());
    }
    let results = search_joined_batch(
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
            Ok::<_, StorageError>(GtsJoinedSubstringResult { result })
        })
        .map_err(|cause| native_diagnostic_to_js(cause.into()))
}

fn probe_rows<'a>(
    coordinates: &'a [u64],
    members: &'a [u8],
    digests: &'a [u8],
) -> impl Iterator<Item = Result<SubstringProbe, JsValue>> + 'a {
    coordinates
        .as_chunks::<5>()
        .0
        .iter()
        .zip(members)
        .zip(digests.as_chunks::<32>().0)
        .map(
            |((&[segment, position, member, length, probe_limit], &flag), &digest)| {
                let target = substring_target([segment, position, member, length], flag, digest)?;
                Ok(SubstringProbe {
                    target,
                    probe_limit,
                })
            },
        )
}

fn substring_target(
    [segment, position, member, length]: [u64; 4],
    member_flag: u8,
    digest: [u8; 32],
) -> Result<SubstringTarget, JsValue> {
    let member = match member_flag {
        0 => None,
        1 => Some(member),
        _ => return Err(JsError::new("substring member flags must be 0 or 1").into()),
    };
    Ok(SubstringTarget {
        segment,
        position,
        member,
        name: ValueName { digest, length },
    })
}

fn take_rows<'a, T>(
    remaining: &mut &'a [T],
    count: usize,
    excess: &str,
) -> Result<&'a [T], JsValue> {
    let (rows, rest) = remaining
        .split_at_checked(count)
        .ok_or_else(|| JsError::new(excess))?;
    *remaining = rest;
    Ok(rows)
}

fn admit_request_columns(
    [coordinates, member_present, digests, literal_lengths]: [u64; 4],
    limits: GtsSubstringBatchLimits,
) -> Result<usize, JsValue> {
    let count = admit_target_columns(coordinates, member_present, digests, 5)?;
    if literal_lengths != count {
        return Err(JsError::new("the substring request columns disagree in length").into());
    }
    let count = usize::try_from(count)
        .map_err(|_| JsError::new("substring request count exceeds the host result range"))?;
    limits
        .admit_requests(count)
        .map_err(native_diagnostic_to_js)?;
    Ok(count)
}

fn admit_joined_request_columns(
    [
        coordinates,
        members,
        digests,
        occurrence_counts,
        literal_lengths,
    ]: [u64; 5],
    limits: GtsSubstringBatchLimits,
    read_limits: &GtsReadLimits,
) -> Result<(), JsValue> {
    let targets = admit_target_columns(coordinates, members, digests, 4)?;
    if occurrence_counts != literal_lengths {
        return Err(JsError::new("the joined substring request columns disagree in length").into());
    }
    let count = usize::try_from(occurrence_counts)
        .map_err(|_| JsError::new("substring request count exceeds the host result range"))?;
    limits
        .admit_requests(count)
        .map_err(native_diagnostic_to_js)?;
    let mut remaining = read_limits.inner.items;
    let targets = usize::try_from(targets)
        .map_err(|_| JsError::new("substring target count exceeds the host result range"))?;
    admit_gts_joined_substring_occurrences(&mut remaining, targets).map_err(native_diagnostic_to_js)
}

fn admit_plan_columns(
    coordinates: u64,
    members: u64,
    digests: u64,
    read_limits: &GtsReadLimits,
) -> Result<usize, JsValue> {
    let count = usize::try_from(admit_target_columns(coordinates, members, digests, 5)?)
        .map_err(|_| JsError::new("substring target count exceeds the host result range"))?;
    admit_gts_substring_probes(count, read_limits.inner).map_err(native_diagnostic_to_js)?;
    Ok(count)
}

fn plan_output_limit(value: JsValue) -> Result<u64, JsValue> {
    unsigned_bigint(
        value,
        "outputLimit must be a bigint",
        "outputLimit exceeds the unsigned 64-bit range",
    )
}

fn admit_target_columns(
    coordinates: u64,
    members: u64,
    digests: u64,
    width: u64,
) -> Result<u64, JsValue> {
    let count = coordinates / width;
    if !coordinates.is_multiple_of(width)
        || !digests.is_multiple_of(32)
        || digests / 32 != count
        || members != count
    {
        return Err(JsError::new("the substring request columns disagree in length").into());
    }
    Ok(count)
}

fn batch_limits(
    max_requests: JsValue,
    max_matches: JsValue,
) -> Result<GtsSubstringBatchLimits, JsValue> {
    Ok(GtsSubstringBatchLimits {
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
    })
}

fn batch_ceiling(value: JsValue, invalid: &str, outside: &str) -> Result<usize, JsValue> {
    usize::try_from(unsigned_bigint(value, invalid, outside)?)
        .map_err(|_| JsError::new(outside).into())
}

fn request_column_length(value: JsValue) -> Result<u64, JsValue> {
    unsigned_bigint(
        value,
        "substring request column lengths must be bigints",
        "substring request column length exceeds the unsigned 64-bit range",
    )
}

fn unsigned_bigint(value: JsValue, invalid: &str, outside: &str) -> Result<u64, JsValue> {
    if !value.is_bigint() {
        return Err(JsError::new(invalid).into());
    }
    u64::try_from(value).map_err(|_| JsError::new(outside).into())
}
