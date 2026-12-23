// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! GTS container read and write through the shared Rust RDF engine.

use std::mem::size_of;
use std::os::raw::c_char;

use purrdf_core::RdfLookaside;
use purrdf_lex::allocation::{Memory, Resident};
use purrdf_rs::gts::{
    AuthenticatedGtsKeyAlgorithmV1, AuthenticatedGtsKeyV1, AuthenticatedGtsPolicyV1,
    AuthenticatedGtsSignaturePolicyV1, GtsDatasetReadError, authenticated_gts_read_limits_v1,
    authenticated_import_gts_v1, has_gts_v2_opener, read_gts_dataset as read_dataset_by_generation,
};
use purrdf_rs::gts::{read_graph, read_graph_with_limits, reader::GtsReadLimits};
use purrdf_rs::gts_write::{to_gts, to_gts_v2};
use purrdf_rs::import_gts_graph;

use crate::buffer::PurrdfBuffer;
use crate::cstr_to_str;
use crate::error::PurrdfError;
use crate::handles::PurrdfDataset;
use crate::handles::{into_handle, publish_handle};
use crate::status::PurrdfStatus;

/// C-ABI whole-read limits for hostile GTS input.
///
/// Authenticated GTS v2 reads apply `encoded_input_bytes`, `items`,
/// `total_decoded_bytes`, and `rows`. The remaining fields retain their GTS v1
/// meanings; in particular, setting `work` to zero does not set a v2 work budget.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PurrdfGtsReadLimits {
    /// Complete encoded input bytes.
    pub encoded_input_bytes: u64,
    /// CBOR sequence item count.
    pub items: u64,
    /// Encoded bytes in one header or frame.
    pub encoded_frame_bytes: u64,
    /// Decoded bytes in one non-blob payload.
    pub decoded_frame_bytes: u64,
    /// Decoded bytes in one blob payload.
    pub decoded_blob_bytes: u64,
    /// Aggregate decoded payload bytes.
    pub total_decoded_bytes: u64,
    /// Accepted term rows.
    pub terms: u64,
    /// Accepted RDF and suppression rows.
    pub rows: u64,
    /// Retained reader metadata entries.
    pub metadata_entries: u64,
    /// Reader diagnostics.
    pub diagnostics: u64,
    /// Measurable reader work events.
    pub work: u64,
}

/// Borrowed caller-pinned public key for authenticated GTS import.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct PurrdfGtsTrustedKeyV1 {
    /// Exact signature key identifier bytes.
    pub key_id: *const u8,
    /// Length of `key_id`.
    pub key_id_len: usize,
    /// 1 for Ed25519 or 2 for the composite algorithm.
    pub algorithm: u32,
    /// Encoded public-key bytes.
    pub public_key: *const u8,
    /// Length of `public_key`.
    pub public_key_len: usize,
}

/// Authentication evidence written by [`purrdf_from_gts_authenticated_v1`].
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PurrdfGtsAuthenticationEvidenceV1 {
    /// 1 for GTS v1 or 2 for GTS v2.
    pub generation: u32,
    /// Final checked head bytes.
    pub observed_head: [u8; 32],
    /// Significant bytes in `observed_head`.
    pub observed_head_len: usize,
    /// Signatures verified under caller-pinned trust.
    pub signatures: usize,
    /// Fully authenticated segments.
    pub authenticated_segments: usize,
    /// Caller-pinned keys admitted before generation dispatch.
    pub trusted_keys_supplied: usize,
}

impl PurrdfGtsReadLimits {
    const DEFAULT: Self = Self {
        encoded_input_bytes: GtsReadLimits::DEFAULT.encoded_input_bytes as u64,
        items: GtsReadLimits::DEFAULT.items as u64,
        encoded_frame_bytes: GtsReadLimits::DEFAULT.encoded_frame_bytes as u64,
        decoded_frame_bytes: GtsReadLimits::DEFAULT.decoded_frame_bytes as u64,
        decoded_blob_bytes: GtsReadLimits::DEFAULT.decoded_blob_bytes as u64,
        total_decoded_bytes: GtsReadLimits::DEFAULT.total_decoded_bytes as u64,
        terms: GtsReadLimits::DEFAULT.terms as u64,
        rows: GtsReadLimits::DEFAULT.rows as u64,
        metadata_entries: GtsReadLimits::DEFAULT.metadata_entries as u64,
        diagnostics: GtsReadLimits::DEFAULT.diagnostics as u64,
        work: GtsReadLimits::DEFAULT.work as u64,
    };
}

fn authenticated_outputs_alias_v1(
    dataset: *mut *mut PurrdfDataset,
    evidence: *mut PurrdfGtsAuthenticationEvidenceV1,
    error: *mut *mut PurrdfError,
) -> bool {
    let outputs = [
        (dataset.addr(), size_of::<*mut PurrdfDataset>()),
        (
            evidence.addr(),
            size_of::<PurrdfGtsAuthenticationEvidenceV1>(),
        ),
        (error.addr(), size_of::<*mut PurrdfError>()),
    ];
    outputs.iter().enumerate().any(|(index, &(start, length))| {
        start != 0
            && outputs[..index].iter().any(|&(other_start, other_length)| {
                other_start != 0
                    && start < other_start.saturating_add(other_length)
                    && other_start < start.saturating_add(length)
            })
    })
}

/// Initialize `*out` with the finite limits for hostile input.
///
/// # Safety
/// `out` must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn purrdf_gts_read_limits_init(out: *mut PurrdfGtsReadLimits) -> i32 {
    unsafe {
        ffi_guard!(PurrdfStatus::Panic as i32, {
            if out.is_null() {
                return PurrdfStatus::NullPointer as i32;
            }
            *out = PurrdfGtsReadLimits::DEFAULT;
            PurrdfStatus::Ok as i32
        })
    }
}

/// Read a GTS v1 or v2 container into a fresh frozen dataset without
/// authenticating its signer.
/// Release `*out_dataset` with `purrdf_dataset_free`.
///
/// This returns the complete RDF 1.2 dataset with native RDF set semantics.
/// Unreadable v2 content or framing fails with diagnostic evidence. Transport
/// metadata and language tag spelling are outside the dataset projection. This
/// is the unauthenticated compatibility entry point; use
/// [`purrdf_from_gts_authenticated_v1`] for caller-pinned trust.
///
/// # Safety
/// `bytes` must be valid for `len` bytes; the out-params must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn purrdf_from_gts(
    bytes: *const u8,
    len: usize,
    out_dataset: *mut *mut PurrdfDataset,
    out_error: *mut *mut PurrdfError,
) -> i32 {
    unsafe {
        ffi_try!(out_error, {
            if bytes.is_null() || out_dataset.is_null() {
                return Err(PurrdfError::new(
                    PurrdfStatus::NullPointer,
                    "null pointer argument to purrdf_from_gts",
                ));
            }
            let slice = std::slice::from_raw_parts(bytes, len);
            *out_dataset = into_handle(read_gts_dataset(slice, None)?);
            Ok(PurrdfStatus::Ok)
        })
    }
}

/// Read a GTS v1 container under caller-selected whole-read limits.
///
/// `limits == NULL` selects finite hostile-input defaults. The legacy
/// [`purrdf_from_gts`] entry point also reads GTS v2 with its finite limits.
/// Zero is a valid inclusive ceiling in every field.
///
/// # Safety
/// `bytes` must be valid for `len` bytes; non-null `limits` and the out-params
/// must be readable/writable respectively.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn purrdf_from_gts_with_limits(
    bytes: *const u8,
    len: usize,
    limits: *const PurrdfGtsReadLimits,
    out_dataset: *mut *mut PurrdfDataset,
    out_error: *mut *mut PurrdfError,
) -> i32 {
    unsafe {
        ffi_try!(out_error, {
            if bytes.is_null() || out_dataset.is_null() {
                return Err(PurrdfError::new(
                    PurrdfStatus::NullPointer,
                    "null pointer argument to purrdf_from_gts_with_limits",
                ));
            }
            let slice = std::slice::from_raw_parts(bytes, len);
            let limits = limits
                .as_ref()
                .map(native_limits)
                .transpose()?
                .unwrap_or(GtsReadLimits::DEFAULT);
            *out_dataset = into_handle(read_gts_dataset(slice, Some(limits))?);
            Ok(PurrdfStatus::Ok)
        })
    }
}

/// Authenticate and read a GTS generation 1 or 2 container under contract V1.
///
/// V1 `signature_policy` must be 1 (every signature and visible segment must
/// authenticate). `expected_head` pins the exact 32-byte final chain state;
/// generation 1 accepts exactly one visible segment because its segments are
/// independently chained.
/// `limits` is required and every ceiling must be finite.
///
/// # Safety
/// Byte spans and key spans must be readable for their stated lengths; the
/// out-params must be writable and occupy disjoint storage. `keys` must name
/// `key_count` records. Aliased output slots are refused before any output write.
/// That refusal returns `InvalidArgument` without changing any output slot,
/// including `out_error`.
#[unsafe(no_mangle)]
#[allow(
    clippy::too_many_arguments,
    reason = "the additive C ABI spells every authenticated-import policy component explicitly"
)]
pub unsafe extern "C" fn purrdf_from_gts_authenticated_v1(
    bytes: *const u8,
    len: usize,
    keys: *const PurrdfGtsTrustedKeyV1,
    key_count: usize,
    signature_policy: u32,
    expected_head: *const u8,
    expected_head_len: usize,
    limits: *const PurrdfGtsReadLimits,
    out_dataset: *mut *mut PurrdfDataset,
    out_evidence: *mut PurrdfGtsAuthenticationEvidenceV1,
    out_error: *mut *mut PurrdfError,
) -> i32 {
    if authenticated_outputs_alias_v1(out_dataset, out_evidence, out_error) {
        return PurrdfStatus::InvalidArgument as i32;
    }
    unsafe {
        ffi_try!(out_error, {
            let mut resident = Resident;
            let mut memory = Memory::new(&mut resident);
            authenticated_import_from_c_with_memory(
                bytes,
                len,
                keys,
                key_count,
                signature_policy,
                expected_head,
                expected_head_len,
                limits,
                out_dataset,
                out_evidence,
                &mut memory,
            )
        })
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "the helper is the allocation-injectable implementation of the additive C ABI"
)]
/// Allocation-injectable implementation of the authenticated C entry point.
///
/// # Safety
/// Every non-null input pointer must be correctly aligned and readable as an
/// initialized value for its stated extent. Both output pointers must be correctly
/// aligned, writable, and byte-disjoint from each other. The pointed-to storage must
/// remain live for the call. These are the public entry point's C caller obligations;
/// direct Rust tests invoking this helper must establish the same conditions.
unsafe fn authenticated_import_from_c_with_memory<S: purrdf_lex::allocation::Admission + ?Sized>(
    bytes: *const u8,
    len: usize,
    keys: *const PurrdfGtsTrustedKeyV1,
    key_count: usize,
    signature_policy: u32,
    expected_head: *const u8,
    expected_head_len: usize,
    limits: *const PurrdfGtsReadLimits,
    out_dataset: *mut *mut PurrdfDataset,
    out_evidence: *mut PurrdfGtsAuthenticationEvidenceV1,
    memory: &mut Memory<'_, S>,
) -> Result<PurrdfStatus, PurrdfError> {
    unsafe {
        if bytes.is_null()
            || keys.is_null()
            || expected_head.is_null()
            || limits.is_null()
            || out_dataset.is_null()
            || out_evidence.is_null()
        {
            return Err(PurrdfError::new(
                PurrdfStatus::NullPointer,
                "null pointer argument to purrdf_from_gts_authenticated_v1",
            ));
        }
        if signature_policy != 1 {
            return Err(PurrdfError::new(
                PurrdfStatus::InvalidArgument,
                "GTS signature policy must be 1 (all trusted)",
            ));
        }
        // SAFETY: the helper contract requires an initialized byte span valid for `len`;
        // `u8` has alignment one, and the span is read only until the import completes.
        let bytes = std::slice::from_raw_parts(bytes, len);
        // SAFETY: the helper contract requires one initialized, correctly aligned limits
        // record that remains readable for this call.
        let limits = native_limits(&*limits)?;
        if expected_head_len != 32 {
            return Err(PurrdfError::new(
                PurrdfStatus::InvalidArgument,
                "GTS expected head must contain exactly 32 bytes",
            ));
        }
        // SAFETY: the helper contract requires an initialized byte span valid for
        // `expected_head_len`; the preceding length check establishes the 32-byte extent.
        let expected_head = std::slice::from_raw_parts(expected_head, expected_head_len)
            .try_into()
            .map_err(|_| {
                PurrdfError::new(
                    PurrdfStatus::InvalidArgument,
                    "GTS expected head must contain exactly 32 bytes",
                )
            })?;
        let trusted = authenticated_keys_from_c(keys, key_count, memory)?;
        let read_limits = authenticated_gts_read_limits_v1(limits);
        let policy = AuthenticatedGtsPolicyV1::new(
            trusted,
            expected_head,
            AuthenticatedGtsSignaturePolicyV1::RequireAllTrusted,
            read_limits,
        )
        .map_err(authenticated_policy_error)?;
        let imported = authenticated_import_gts_v1(bytes, &policy).map_err(|diagnostic| {
            PurrdfError::from_owned_diagnostic(PurrdfStatus::GtsError, diagnostic)
        })?;
        let (dataset, evidence) = imported.into_parts();
        let observed_head: [u8; 32] = evidence.observed_head().try_into().map_err(|_| {
            PurrdfError::new(
                PurrdfStatus::GtsError,
                "authenticated GTS head does not fit the C evidence record",
            )
        })?;
        let published_evidence = PurrdfGtsAuthenticationEvidenceV1 {
            generation: evidence.generation().code(),
            observed_head,
            observed_head_len: 32,
            signatures: evidence.signatures(),
            authenticated_segments: evidence.authenticated_segments(),
            trusted_keys_supplied: evidence.trusted_keys_supplied(),
        };
        let published_dataset =
            admit_authenticated_dataset_handle(PurrdfDataset::new(dataset), memory)?;
        // SAFETY: the helper contract requires disjoint, correctly aligned writable output
        // records. The public entry point checks their byte ranges before calling here, and
        // direct Rust callers carry the same obligation. Both writes occur only after every
        // fallible allocation and conversion above has succeeded.
        *out_evidence = published_evidence;
        *out_dataset = publish_handle(published_dataset);
        Ok(PurrdfStatus::Ok)
    }
}

fn admit_authenticated_dataset_handle<S: purrdf_lex::allocation::Admission + ?Sized>(
    dataset: PurrdfDataset,
    memory: &mut Memory<'_, S>,
) -> Result<Box<PurrdfDataset>, PurrdfError> {
    memory.boxed(dataset).map_err(|cause| {
        PurrdfError::from_owned_diagnostic(PurrdfStatus::StorageError, cause.into())
    })
}

fn authenticated_policy_error(diagnostic: purrdf_core::RdfDiagnostic) -> PurrdfError {
    let status = if matches!(
        diagnostic.code.as_str(),
        "rdf-storage-refused" | "rdf-capacity-exhausted"
    ) {
        PurrdfStatus::StorageError
    } else {
        PurrdfStatus::InvalidArgument
    };
    PurrdfError::from_owned_diagnostic(status, diagnostic)
}

/// Copy a C trusted-key table through one caller-supplied storage account.
///
/// # Safety
/// `keys` must be correctly aligned and readable as `key_count` initialized
/// records. Every non-null byte span in those records must be readable for its
/// stated length and remain live until this function returns.
unsafe fn authenticated_keys_from_c<S: purrdf_lex::allocation::Admission + ?Sized>(
    keys: *const PurrdfGtsTrustedKeyV1,
    key_count: usize,
    memory: &mut Memory<'_, S>,
) -> Result<Vec<AuthenticatedGtsKeyV1>, PurrdfError> {
    unsafe {
        let mut trusted = Vec::new();
        memory.reserve(&mut trusted, key_count).map_err(|cause| {
            PurrdfError::from_owned_diagnostic(PurrdfStatus::StorageError, cause.into())
        })?;
        // SAFETY: the helper contract requires `keys` to name `key_count` initialized,
        // correctly aligned records that remain readable for this call.
        for key in std::slice::from_raw_parts(keys, key_count) {
            if key.key_id.is_null() || key.public_key.is_null() {
                return Err(PurrdfError::new(
                    PurrdfStatus::NullPointer,
                    "null byte span in GTS trusted key",
                ));
            }
            let algorithm = match key.algorithm {
                1 => AuthenticatedGtsKeyAlgorithmV1::Ed25519,
                2 => AuthenticatedGtsKeyAlgorithmV1::Composite,
                _ => {
                    return Err(PurrdfError::new(
                        PurrdfStatus::InvalidArgument,
                        "GTS trusted-key algorithm must be 1 or 2",
                    ));
                }
            };
            // SAFETY: the helper contract requires every initialized key record to name
            // readable byte spans of the stated lengths. Byte spans need no stronger
            // alignment and are copied before the caller can mutate them.
            let key_id = std::slice::from_raw_parts(key.key_id, key.key_id_len);
            let public_key = std::slice::from_raw_parts(key.public_key, key.public_key_len);
            let key =
                AuthenticatedGtsKeyV1::try_from_slices_with(key_id, algorithm, public_key, memory)
                    .map_err(|diagnostic| {
                        PurrdfError::from_owned_diagnostic(PurrdfStatus::StorageError, diagnostic)
                    })?;
            memory.push(&mut trusted, key).map_err(|cause| {
                PurrdfError::from_owned_diagnostic(PurrdfStatus::StorageError, cause.into())
            })?;
        }
        Ok(trusted)
    }
}

fn read_gts_dataset(
    bytes: &[u8],
    limits: Option<GtsReadLimits>,
) -> Result<PurrdfDataset, PurrdfError> {
    if has_gts_v2_opener(bytes) {
        if limits.is_some() {
            return Err(PurrdfError::new(
                PurrdfStatus::InvalidArgument,
                "The requested limits apply to GTS v1. Use purrdf_from_gts for GTS v2 with its finite limits.",
            ));
        }
        let dataset = read_dataset_by_generation(bytes).map_err(|error| match error {
            GtsDatasetReadError::Legacy(diagnostic)
            | GtsDatasetReadError::GenerationTwo(diagnostic) => {
                PurrdfError::from_owned_diagnostic(PurrdfStatus::GtsError, diagnostic)
            }
            error => PurrdfError::new(PurrdfStatus::GtsError, error.to_string()),
        })?;
        return Ok(PurrdfDataset::new(dataset));
    }
    // The canonical fold-back: read the GTS container into a graph, then import
    // it into the IR. `import_gts_graph` resolves forward reifier bindings.
    let graph = match limits {
        Some(limits) => read_graph_with_limits(bytes, true, limits),
        None => read_graph(bytes, true),
    }
    .map_err(|diagnostic| PurrdfError::from_owned_diagnostic(PurrdfStatus::GtsError, diagnostic))?;
    let bundle = import_gts_graph(graph).map_err(|diagnostic| {
        PurrdfError::from_owned_diagnostic(PurrdfStatus::GtsError, diagnostic)
    })?;
    Ok(PurrdfDataset::new(bundle.dataset))
}

fn native_limits(limits: &PurrdfGtsReadLimits) -> Result<GtsReadLimits, PurrdfError> {
    let convert = |name: &str, value: u64| {
        usize::try_from(value).map_err(|_| {
            PurrdfError::new(
                PurrdfStatus::InvalidArgument,
                format!("GTS read limit {name} does not fit this host"),
            )
        })
    };
    Ok(GtsReadLimits {
        encoded_input_bytes: convert("encoded_input_bytes", limits.encoded_input_bytes)?,
        items: convert("items", limits.items)?,
        encoded_frame_bytes: convert("encoded_frame_bytes", limits.encoded_frame_bytes)?,
        decoded_frame_bytes: convert("decoded_frame_bytes", limits.decoded_frame_bytes)?,
        decoded_blob_bytes: convert("decoded_blob_bytes", limits.decoded_blob_bytes)?,
        total_decoded_bytes: convert("total_decoded_bytes", limits.total_decoded_bytes)?,
        terms: convert("terms", limits.terms)?,
        rows: convert("rows", limits.rows)?,
        metadata_entries: convert("metadata_entries", limits.metadata_entries)?,
        diagnostics: convert("diagnostics", limits.diagnostics)?,
        work: convert("work", limits.work)?,
    })
}

/// Borrowed input for a certified shard query. The name is an exact UTF-8
/// identifier without a terminator. The library performs no path lookup.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct PurrdfGtsShardInputV1 {
    /// Name in the authorized request document.
    pub name: *const u8,
    /// Name byte length.
    pub name_len: usize,
    /// Immutable publication or source.
    pub bytes: *const u8,
    /// File byte length.
    pub len: usize,
}

/// Certify a public shard set and evaluate a SPARQL evidence request.
///
/// Supply trusted request JSON and a table of files in request order,
/// publication followed by source for each pair, beginning with the set.
/// The request carries the history, projection, file pins, query, page mode,
/// page parameters, workspace and output ceilings. Successful output is the
/// structured witness JSON, including incomplete coverage and count bounds.
/// Release it with `purrdf_buffer_free`. An invalid request, untrusted file,
/// unsupported query or storage refusal leaves the output unchanged.
///
/// # Safety
/// Supply aligned initialized inputs readable for their stated lengths,
/// including every nested byte range, throughout this call. Output locations
/// must be writable, disjoint from all input and distinct from one another.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn purrdf_gts_shard_query_v1(
    request: *const u8,
    request_len: usize,
    files: *const PurrdfGtsShardInputV1,
    file_count: usize,
    limits: *const PurrdfGtsReadLimits,
    out_buffer: *mut *mut PurrdfBuffer,
    out_error: *mut *mut PurrdfError,
) -> i32 {
    if !out_buffer.is_null() && out_buffer.cast::<*mut PurrdfError>() == out_error {
        return PurrdfStatus::InvalidArgument as i32;
    }
    // SAFETY: the caller guarantees readable initialized extents, and the
    // output is published only after allocation and validation succeed.
    unsafe {
        ffi_try!(out_error, {
            if request.is_null() || files.is_null() || limits.is_null() || out_buffer.is_null() {
                return Err(PurrdfError::new(
                    PurrdfStatus::NullPointer,
                    "missing GTS shard input or output",
                ));
            }
            let limits = native_limits(&*limits)?;
            if file_count > isize::MAX as usize / size_of::<PurrdfGtsShardInputV1>()
                || request_len > isize::MAX as usize
            {
                return Err(PurrdfError::new(
                    PurrdfStatus::InvalidArgument,
                    "GTS request extent exceeds this host",
                ));
            }
            let mut rows = std::slice::from_raw_parts(files, file_count).iter();
            let mut resident = Resident;
            let mut memory = Memory::new(&mut resident);
            let result = purrdf_validate::shard_query::execute_shard_request(
                std::slice::from_raw_parts(request, request_len),
                limits,
                |name, left| {
                    let invalid = || {
                        purrdf_core::RdfDiagnostic::error(
                            "gts-shard-input",
                            "expected each authorized file in request order",
                        )
                    };
                    let row = rows.next().ok_or_else(invalid)?;
                    if row.name.is_null()
                        || row.bytes.is_null()
                        || row.name_len != name.len()
                        || row.len > isize::MAX as usize
                        || std::slice::from_raw_parts(row.name, row.name_len) != name.as_bytes()
                    {
                        return Err(invalid());
                    }
                    if row.len > left {
                        return Err(purrdf_validate::native_error::diagnostic(
                            "gts-shard-operation",
                            purrdf_rs::gts::reader::GtsReadLimitError::input(
                                (limits.encoded_input_bytes - left).saturating_add(row.len),
                                limits,
                            ),
                            None,
                        ));
                    }
                    let mut bytes = Vec::new();
                    memory.reserve(&mut bytes, row.len)?;
                    bytes.extend_from_slice(std::slice::from_raw_parts(row.bytes, row.len));
                    Ok(bytes)
                },
            )
            .map_err(|diagnostic| {
                PurrdfError::from_owned_diagnostic(PurrdfStatus::GtsError, diagnostic)
            })?;
            if rows.next().is_some() {
                return Err(PurrdfError::new(
                    PurrdfStatus::InvalidArgument,
                    "extra GTS shard input",
                ));
            }
            let output = memory.boxed(PurrdfBuffer::from(result)).map_err(|cause| {
                PurrdfError::from_owned_diagnostic(PurrdfStatus::StorageError, cause.into())
            })?;
            *out_buffer = publish_handle(output);
            Ok(PurrdfStatus::Ok)
        })
    }
}

/// Write a frozen dataset to canonical GTS v1 bytes under `profile`
/// (e.g. `"dist"`). The output goes to `*out_buffer` (free with
/// `purrdf_buffer_free`).
///
/// # Safety
/// `dataset` must be a live handle; `profile` must be a NUL-terminated C string;
/// the out-params must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn purrdf_to_gts(
    dataset: *const PurrdfDataset,
    profile: *const c_char,
    out_buffer: *mut *mut PurrdfBuffer,
    out_error: *mut *mut PurrdfError,
) -> i32 {
    unsafe {
        ffi_try!(out_error, {
            if dataset.is_null() || profile.is_null() || out_buffer.is_null() {
                return Err(PurrdfError::new(
                    PurrdfStatus::NullPointer,
                    "null pointer argument to purrdf_to_gts",
                ));
            }
            let profile = cstr_to_str(profile)?;
            let bytes = to_gts(
                PurrdfDataset::dataset(dataset),
                &RdfLookaside::default(),
                profile,
            )
            .map_err(|diagnostic| {
                PurrdfError::from_owned_diagnostic(PurrdfStatus::GtsError, diagnostic)
            })?;
            *out_buffer = into_handle(PurrdfBuffer::from(bytes));
            Ok(PurrdfStatus::Ok)
        })
    }
}

/// Write a frozen dataset as one committed GTS v2 segment in arrival order.
/// Release the returned `*out_buffer` with `purrdf_buffer_free`.
///
/// Preserves RDF 1.2 statements, scoped blank identities and empty named graphs.
/// Used composite literals require valid lexical forms and blank-free contents.
/// # Safety
/// `dataset` must be a live handle and the out-params must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn purrdf_to_gts_v2(
    dataset: *const PurrdfDataset,
    out_buffer: *mut *mut PurrdfBuffer,
    out_error: *mut *mut PurrdfError,
) -> i32 {
    unsafe {
        ffi_try!(out_error, {
            if dataset.is_null() || out_buffer.is_null() {
                return Err(PurrdfError::new(
                    PurrdfStatus::NullPointer,
                    "null pointer argument to purrdf_to_gts_v2",
                ));
            }
            let bytes = to_gts_v2(PurrdfDataset::dataset(dataset)).map_err(|diagnostic| {
                PurrdfError::from_owned_diagnostic(PurrdfStatus::GtsError, diagnostic)
            })?;
            let buffer = Memory::new(&mut Resident)
                .boxed(PurrdfBuffer::from(bytes))
                .map_err(|cause| {
                    PurrdfError::from_owned_diagnostic(PurrdfStatus::StorageError, cause.into())
                })?;
            *out_buffer = publish_handle(buffer);
            Ok(PurrdfStatus::Ok)
        })
    }
}

#[cfg(test)]
mod authenticated_storage_tests {
    use std::mem::size_of;
    use std::ptr;

    use purrdf_core::RdfDatasetBuilder;
    use purrdf_lex::allocation::{Ceiling, Memory};

    use super::{
        AuthenticatedGtsKeyV1, PurrdfDataset, PurrdfGtsAuthenticationEvidenceV1,
        PurrdfGtsReadLimits, PurrdfGtsTrustedKeyV1, admit_authenticated_dataset_handle,
        authenticated_import_from_c_with_memory, authenticated_keys_from_c,
    };

    #[test]
    fn shard_inputs_require_exact_pair_order_and_publish_one_owned_answer() {
        use super::{PurrdfGtsShardInputV1, purrdf_gts_shard_query_v1};
        use crate::{
            buffer::{purrdf_buffer_data, purrdf_buffer_free},
            error::purrdf_error_free,
            status::PurrdfStatus,
        };
        use purrdf_lex::json::{self, Value};
        let files =
            json::record::read_document(include_bytes!("../../rdf/tests/gts_shard_hosts.json"))
                .unwrap();
        let root =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../gts/tests/golden/snapshot");
        let names = files
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|entry| ["file", "source"].map(|k| entry[k].as_str().unwrap()))
            .collect::<Vec<_>>();
        let bodies = names
            .iter()
            .map(|name| std::fs::read(root.join(format!("{name}.bin"))).unwrap())
            .collect::<Vec<_>>();
        let mut inputs = names
            .iter()
            .zip(&bodies)
            .map(|(name, bytes)| PurrdfGtsShardInputV1 {
                name: name.as_ptr(),
                name_len: name.len(),
                bytes: bytes.as_ptr(),
                len: bytes.len(),
            })
            .collect::<Vec<_>>();
        let request = json::write_compact(&Value::object([
            ("history", Value::from("4d".repeat(32))),
            ("projection", "visible".into()),
            ("files", files.clone()),
            (
                "query",
                "SELECT (COUNT(*) AS ?n) WHERE { ?s <https://example.org/p> ?x }".into(),
            ),
            ("mode", "core".into()),
            ("workspace", 16_000_000.into()),
            ("pages", Value::Array(Vec::new())),
            ("max_output", 1_000_000.into()),
        ]));
        let mut output = ptr::null_mut();
        let mut error = ptr::null_mut();
        let limits = PurrdfGtsReadLimits::DEFAULT;
        // SAFETY: the request, records, names and files outlive both calls.
        // Each out parameter has distinct storage and each owner is freed once.
        unsafe {
            inputs.swap(0, 1);
            assert_eq!(
                purrdf_gts_shard_query_v1(
                    request.as_ptr(),
                    request.len(),
                    inputs.as_ptr(),
                    inputs.len(),
                    &raw const limits,
                    &raw mut output,
                    &raw mut error
                ),
                PurrdfStatus::GtsError as i32
            );
            assert!(output.is_null());
            purrdf_error_free(error);
            error = ptr::null_mut();
            inputs.swap(0, 1);
            assert_eq!(
                purrdf_gts_shard_query_v1(
                    request.as_ptr(),
                    request.len(),
                    inputs.as_ptr(),
                    inputs.len(),
                    &raw const limits,
                    &raw mut output,
                    &raw mut error
                ),
                PurrdfStatus::Ok as i32
            );
            assert!(!output.is_null());
            assert!(error.is_null());
            let mut bytes = ptr::null();
            let mut len = 0;
            assert_eq!(
                purrdf_buffer_data(output, &raw mut bytes, &raw mut len),
                PurrdfStatus::Ok as i32
            );
            assert!(!bytes.is_null() && len > 0);
            // The handle owns these bytes until free. The parser returns an owned document.
            let answer = json::record::read_document(std::slice::from_raw_parts(bytes, len));
            purrdf_buffer_free(output);
            let answer = answer.unwrap();
            assert_eq!(
                answer["fields"]["result"]["value"]["fields"]["exact"]["value"].as_str(),
                Some("2")
            );
        }
    }

    #[test]
    fn c_key_table_refuses_before_partial_publication_and_accepts_exact_storage() {
        let key_id = [7; 4];
        let public_key = [9; 32];
        let key = PurrdfGtsTrustedKeyV1 {
            key_id: key_id.as_ptr(),
            key_id_len: key_id.len(),
            algorithm: 1,
            public_key: public_key.as_ptr(),
            public_key_len: public_key.len(),
        };
        let refused = unsafe {
            authenticated_keys_from_c(&raw const key, 1, &mut Memory::new(&mut Ceiling(0)))
        };
        assert_eq!(
            refused
                .expect_err("the C key table refuses unadmitted storage")
                .code,
            super::PurrdfStatus::StorageError
        );

        let table_only = unsafe {
            authenticated_keys_from_c(
                &raw const key,
                1,
                &mut Memory::new(&mut Ceiling(size_of::<AuthenticatedGtsKeyV1>())),
            )
        };
        assert_eq!(
            table_only
                .expect_err("the table alone cannot admit either owned key span")
                .code,
            super::PurrdfStatus::StorageError
        );

        let exact = size_of::<AuthenticatedGtsKeyV1>() + key_id.len() + public_key.len();
        let admitted = unsafe {
            authenticated_keys_from_c(&raw const key, 1, &mut Memory::new(&mut Ceiling(exact)))
        }
        .expect("the table and both key spans fit their exact C storage account");
        assert_eq!(admitted[0].key_id(), key_id);
        assert_eq!(admitted[0].public_key(), public_key);
    }

    #[test]
    fn c_dataset_handle_allocation_is_fallible_before_publication() {
        let dataset = || {
            PurrdfDataset::new(
                RdfDatasetBuilder::new()
                    .freeze()
                    .expect("the empty test dataset freezes"),
            )
        };
        let refused =
            admit_authenticated_dataset_handle(dataset(), &mut Memory::new(&mut Ceiling(0)))
                .expect_err("an unadmitted authenticated dataset handle is refused");
        assert_eq!(refused.code, super::PurrdfStatus::StorageError);

        admit_authenticated_dataset_handle(
            dataset(),
            &mut Memory::new(&mut Ceiling(size_of::<PurrdfDataset>())),
        )
        .expect("the exact dataset-handle allocation remains valid");
    }

    #[test]
    fn c_storage_refusal_leaves_dataset_and_evidence_outputs_unchanged() {
        let bytes = [0_u8];
        let key_id = [7_u8; 4];
        let public_key = [9_u8; 32];
        let key = PurrdfGtsTrustedKeyV1 {
            key_id: key_id.as_ptr(),
            key_id_len: key_id.len(),
            algorithm: 1,
            public_key: public_key.as_ptr(),
            public_key_len: public_key.len(),
        };
        let expected_head = [3_u8; 32];
        let limits = PurrdfGtsReadLimits::DEFAULT;
        let dataset_sentinel = ptr::dangling_mut::<PurrdfDataset>();
        let mut dataset = dataset_sentinel;
        let evidence_sentinel = PurrdfGtsAuthenticationEvidenceV1 {
            generation: 91,
            observed_head: [92; 32],
            observed_head_len: 93,
            signatures: 94,
            authenticated_segments: 95,
            trusted_keys_supplied: 96,
        };
        let mut evidence = evidence_sentinel;

        let refused = unsafe {
            authenticated_import_from_c_with_memory(
                bytes.as_ptr(),
                bytes.len(),
                &raw const key,
                1,
                1,
                expected_head.as_ptr(),
                expected_head.len(),
                &raw const limits,
                &raw mut dataset,
                &raw mut evidence,
                &mut Memory::new(&mut Ceiling(0)),
            )
        };

        assert_eq!(
            refused
                .expect_err("zero storage refuses the C key table before input parsing")
                .code,
            super::PurrdfStatus::StorageError
        );
        assert_eq!(dataset, dataset_sentinel);
        assert_eq!(evidence, evidence_sentinel);
    }
}
