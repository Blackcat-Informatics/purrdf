// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Bounded request and evidence JSON for native file and memory hosts.

use super::{ShardInputs, ShardPlan, refused};
use purrdf_core::RdfDiagnostic;
use purrdf_gts::reader::{GtsReadLimitError, GtsReadLimits};
use purrdf_lex::allocation::{Ceiling, Memory, Resident, StorageError};
use purrdf_lex::json::{
    self, Value,
    record::{DecodeError, FromJsonNative, Record, RecordAllocation, items_with_memory},
};
use purrdf_rdf::gts::ShardFile;
use std::cell::RefCell;

const OPERATION: &str = "gts-shard-operation";

struct Input {
    file: String,
    source: String,
    publication: String,
    state: String,
}

impl Input {
    fn decode(value: &Value, allocation: &dyn RecordAllocation) -> Result<Self, DecodeError> {
        let mut fields = Record::new_native(value, "authenticated GTS input", Some(allocation))?;
        let input = Self {
            file: fields.required_native("file")?,
            source: fields.required_native("source")?,
            publication: fields.required_native("publication")?,
            state: fields.required_native("state")?,
        };
        fields.deny_unknown()?;
        Ok(input)
    }
}

struct Request {
    history: String,
    projection: String,
    files: Vec<Input>,
    query: String,
    mode: String,
    pages: Vec<u64>,
    workspace: u64,
    max_output: u64,
}

impl Request {
    fn decode(
        value: &Value,
        allocation: &dyn RecordAllocation,
        memory: &RefCell<Memory<'_, Ceiling>>,
    ) -> Result<Self, DecodeError> {
        let mut fields = Record::new_native(value, "GTS shard query", Some(allocation))?;
        let request = Self {
            history: fields.required_native("history")?,
            projection: fields.required_native("projection")?,
            files: fields.required_with("files", |items| {
                items_with_memory(items, memory, Some(allocation), |item| {
                    Input::decode(item, allocation)
                })
            })?,
            query: fields.required_native("query")?,
            mode: fields.required_native("mode")?,
            pages: fields.required_with("pages", |items| {
                items_with_memory(items, memory, Some(allocation), |item| {
                    u64::from_json_native(item, Some(allocation))
                })
            })?,
            workspace: fields.required_native("workspace")?,
            max_output: fields.required_native("max_output")?,
        };
        fields.deny_unknown()?;
        Ok(request)
    }
}

fn pin(s: &str) -> Result<[u8; 32], RdfDiagnostic> {
    purrdf_hash::hex::decode_32_canonical(s).ok_or_else(|| {
        RdfDiagnostic::error(
            "gts-shard-pin",
            "expected a 32-byte lowercase hexadecimal pin",
        )
    })
}

/// Reconstruct a public shard set and return its scoped SPARQL witnesses as
/// structured JSON. Supply trusted request bytes. Each file pair supplies
/// its publication then source, set first. The callback receives the exact
/// name and remaining aggregate file budget. It must authorize each read.
/// The request document has a separate encoded input limit. Every declared
/// field occurs exactly once, including inside each file record.
///
/// # Errors
/// Returns a native diagnostic on invalid request, transport or certification,
/// unsupported algebra, storage refusal or output overflow. Missing deciding
/// blocks remain in the answer where the plan permits partial evidence.
pub fn execute_shard_request(
    request: &[u8],
    limits: GtsReadLimits,
    mut read: impl FnMut(&str, usize) -> Result<Vec<u8>, RdfDiagnostic>,
) -> Result<String, RdfDiagnostic> {
    if request.len() > limits.encoded_input_bytes {
        return Err(refused(GtsReadLimitError::input(request.len(), limits)));
    }
    let request = crate::json_config::decode_record(
        request,
        OPERATION,
        usize::MAX,
        json::Limits::DEFAULT,
        Request::decode,
    )?;
    let history = pin(&request.history)?;
    let plan = ShardPlan::prepare(&request.query)?;
    let mut inputs = ShardInputs::new(limits);
    for file in request.files {
        let publication = pin(&file.publication)?;
        let state = pin(&file.state)?;
        let bytes = read(&file.file, limits.encoded_input_bytes - inputs.bytes)?;
        let total = inputs
            .bytes
            .checked_add(bytes.len())
            .ok_or(StorageError::SizeOverflow)?;
        if total > limits.encoded_input_bytes {
            return Err(refused(GtsReadLimitError::input(total, limits)));
        }
        let source = read(&file.source, limits.encoded_input_bytes - total)?;
        inputs.add(ShardFile {
            publication,
            state,
            bytes,
            source,
        })?;
    }
    let set = inputs.certify(history, &request.projection, &request.pages)?;
    let answer = set.query_evidence(&plan, &request.mode, request.workspace)?;
    let mut resident = Resident;
    let mut memory = Memory::new(&mut resident);
    let json = crate::native_error::to_json_with_memory(&answer, &mut memory)
        .map_err(|e| crate::native_error::diagnostic(OPERATION, e, e.storage_error()))?;
    json::write_bounded_with_memory(
        &json,
        json::Format::COMPACT,
        request.max_output,
        &mut memory,
    )
    .map_err(|e| match e {
        json::WriteError::Storage(cause) => {
            crate::native_error::diagnostic(OPERATION, e, Some(cause))
        }
        json::WriteError::Bytes { .. } => refused(e),
    })
}

struct Approval {
    history: String,
    publication: String,
    state: String,
    projection: String,
    dataset: String,
    manifest: String,
    receipt_sha256: String,
}

impl Approval {
    fn decode(value: &Value, allocation: &dyn RecordAllocation) -> Result<Self, DecodeError> {
        let mut fields = Record::new_native(
            value,
            "authorized strict RDF reconstruction",
            Some(allocation),
        )?;
        let approval = Self {
            history: fields.required_native("history")?,
            publication: fields.required_native("publication")?,
            state: fields.required_native("state")?,
            projection: fields.required_native("projection")?,
            dataset: fields.required_native("dataset")?,
            manifest: fields.required_native("manifest")?,
            receipt_sha256: fields.required_native("receipt_sha256")?,
        };
        fields.deny_unknown()?;
        Ok(approval)
    }
}

struct TrustedDigest([u8; 32]);
impl purrdf_core::SegmentedReceiptAuthority for TrustedDigest {
    fn authenticate(&self, receipt: &[u8]) -> Result<(), purrdf_core::SegmentedError> {
        if purrdf_hash::sha2::Sha256::digest(receipt) == self.0 {
            Ok(())
        } else {
            Err(purrdf_core::SegmentedError::SnapshotMismatch)
        }
    }
}

impl super::ShardQueries {
    /// Reopen a certified public set under an independently authenticated JSON
    /// approval. Pin the exact receipt with receipt_sha256 and supply the
    /// selected public history, publication, state, projection, dataset and
    /// manifest. Repeated approval fields are invalid. The encoded input
    /// ceiling covers all three buffers together.
    ///
    /// # Errors
    /// Returns a diagnostic for an invalid approval, failed authentication,
    /// mismatched set or storage and transport refusal.
    pub fn reopen(
        bytes: Vec<u8>,
        receipt: &[u8],
        approval: &[u8],
        limits: GtsReadLimits,
    ) -> Result<Self, RdfDiagnostic> {
        use purrdf_gts::v2::snapshot::native::ShardSetIdentity;
        let total = bytes
            .len()
            .checked_add(receipt.len())
            .and_then(|n| n.checked_add(approval.len()))
            .ok_or(StorageError::SizeOverflow)?;
        if total > limits.encoded_input_bytes {
            return Err(refused(GtsReadLimitError::input(total, limits)));
        }
        let approved = crate::json_config::decode_record(
            approval,
            OPERATION,
            usize::MAX,
            json::Limits::DEFAULT,
            |value, allocation, _| Approval::decode(value, allocation),
        )?;
        let expected = ShardSetIdentity {
            history: pin(&approved.history)?,
            publication: pin(&approved.publication)?,
            state: pin(&approved.state)?,
            dataset: pin(&approved.dataset)?,
            manifest: pin(&approved.manifest)?,
            variant: super::variant(&approved.projection)?,
        };
        let transport = super::transport_bounds(limits);
        let archive = purrdf_rdf::gts::ShardArchive::reopen(
            bytes,
            expected,
            receipt,
            &TrustedDigest(pin(&approved.receipt_sha256)?),
            limits.encoded_input_bytes - approval.len(),
            transport,
        )
        .map_err(refused)?;
        Ok(Self::new(archive, limits, transport))
    }
}
