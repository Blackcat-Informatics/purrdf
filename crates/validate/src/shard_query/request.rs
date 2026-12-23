// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Bounded request and evidence JSON for native file and memory hosts.

use super::{ShardInputs, ShardPlan, refused};
use purrdf_core::RdfDiagnostic;
use purrdf_gts::reader::GtsReadLimits;
use purrdf_lex::allocation::{Memory, Resident};
use purrdf_lex::json::{self, record::FromJson};
use purrdf_rdf::gts::ShardFile;

struct Input {
    file: String,
    source: String,
    publication: String,
    state: String,
}

purrdf_lex::json_record!(impl FromJson for Input as "authenticated GTS input" {
    "file"=>file:required,"source"=>source:required,"publication"=>publication:required,"state"=>state:required,
});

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

purrdf_lex::json_record!(impl FromJson for Request as "GTS shard query" {
    "history"=>history:required,"projection"=>projection:required,"files"=>files:required,"query"=>query:required,
    "mode"=>mode:required,"pages"=>pages:required,"workspace"=>workspace:required,"max_output"=>max_output:required,
});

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
/// The request document has a separate encoded input limit.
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
        return Err(refused(purrdf_gts::reader::GtsReadLimitError::input(
            request.len(),
            limits,
        )));
    }
    let request = Request::from_json(&json::record::read_document(request).map_err(refused)?)
        .map_err(refused)?;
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
            .filter(|&n| n <= limits.encoded_input_bytes)
            .ok_or_else(|| {
                RdfDiagnostic::error("gts-shard-file", "file provider exceeded the input limit")
            })?;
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
    let json = crate::native_error::to_json_with_memory(&answer, &mut memory).map_err(refused)?;
    json::write_bounded_with_memory(
        &json,
        json::Format::COMPACT,
        request.max_output,
        &mut memory,
    )
    .map_err(refused)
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

purrdf_lex::json_record!(impl FromJson for Approval as "authorized strict RDF reconstruction" {
    "history"=>history:required,"publication"=>publication:required,"state"=>state:required,
    "projection"=>projection:required,"dataset"=>dataset:required,"manifest"=>manifest:required,
    "receipt_sha256"=>receipt_sha256:required,
});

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
    /// manifest. The encoded input ceiling covers all three buffers together.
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
            .saturating_add(receipt.len())
            .saturating_add(approval.len());
        if total > limits.encoded_input_bytes {
            return Err(refused(purrdf_gts::reader::GtsReadLimitError::input(
                total, limits,
            )));
        }
        let approved =
            Approval::from_json(&json::record::read_document(approval).map_err(refused)?)
                .map_err(refused)?;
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
