// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Shared host boundary for batched whole-read GTS substring search.

use purrdf_gts::reader::{GtsReadLimitError, GtsReadLimits};
use purrdf_gts::v2::{
    SignatureInputs, SubstringCoverage, SubstringDecision, SubstringSearch, SubstringTarget,
    WholeSubstringRead,
};
use purrdf_hash::error::NativeError;
use purrdf_lex::allocation::{Memory, Resident, retain_native_cause};

use crate::RdfDiagnostic;
use crate::gts::authenticated_gts_read_limits_v1;
use crate::gts_core::read_limit_failure;

/// One request within a whole-input substring batch.
#[derive(Clone, Copy, Debug)]
pub struct GtsSubstringRequest<'a> {
    /// The exact occurrence in the supplied image.
    pub target: SubstringTarget,
    /// Literal octets to match, with no text conversion.
    pub literal: &'a [u8],
    /// Maximum number of tests the filter may require.
    pub probe_limit: u64,
}

/// Selection, coverage and exact hit offsets for one request.
#[derive(Debug)]
pub struct GtsSubstringResult {
    /// Native selection and exact coverage.
    pub search: SubstringSearch,
    /// Zero-based decoded byte offsets in ascending order, including overlaps.
    pub matches: Vec<u64>,
}

impl GtsSubstringResult {
    /// Stable host label of the native probe decision.
    #[must_use]
    pub const fn decision(&self) -> &'static str {
        match self.search.plan.decision {
            SubstringDecision::Unknown => "unknown",
            SubstringDecision::Possible => "possible",
            SubstringDecision::Exclude => "exclude",
        }
    }

    /// Stable host label of the native scan coverage.
    #[must_use]
    pub const fn coverage(&self) -> &'static str {
        match self.search.coverage {
            SubstringCoverage::Excluded => "excluded",
            SubstringCoverage::Scanned { .. } => "scanned",
            SubstringCoverage::Incomplete => "incomplete",
        }
    }

    /// Bytes supplied to the exact matcher during this query.
    #[must_use]
    pub const fn body_bytes(&self) -> u64 {
        match self.search.coverage {
            SubstringCoverage::Scanned { body_bytes } => body_bytes,
            SubstringCoverage::Excluded | SubstringCoverage::Incomplete => 0,
        }
    }
}

/// Search a batch in request order using one completed read of the immutable
/// input and the caller's audience and signature inputs.
///
/// The host read limits bound the complete encoded input and the shared GTS
/// read. The match limit bounds the total number of offsets across results
/// before the result is materialized. The input is read even for an empty
/// request batch.
///
/// # Errors
/// Returns a read, allocation or aggregate match-limit diagnostic. On an
/// error no partial batch is returned.
pub fn probe_gts_substrings(
    bytes: &[u8],
    audience: &[u8],
    requests: &[GtsSubstringRequest<'_>],
    limits: GtsReadLimits,
    signatures: &SignatureInputs<'_>,
    max_matches: usize,
) -> Result<Vec<GtsSubstringResult>, RdfDiagnostic> {
    if bytes.len() > limits.encoded_input_bytes {
        return Err(read_limit_failure(GtsReadLimitError::input(
            bytes.len(),
            limits,
        )));
    }
    let read = WholeSubstringRead::read(
        bytes,
        authenticated_gts_read_limits_v1(limits),
        signatures,
        audience,
    )
    .map_err(|error| native_diagnostic("gts-substring-read", error))?;
    let mut resident = Resident;
    let mut memory = Memory::new(&mut resident);
    let mut remaining = max_matches;
    memory.try_map(requests.iter(), |request, memory| {
        let mut matches = Vec::new();
        let mut failure = None;
        let search = read.search(
            request.target,
            audience,
            request.literal,
            request.probe_limit,
            |offset| {
                if failure.is_some() {
                    return;
                }
                let Some(next) = remaining.checked_sub(1) else {
                    failure = Some(match_limit_diagnostic(max_matches, memory));
                    return;
                };
                match memory.push(&mut matches, offset) {
                    Ok(()) => remaining = next,
                    Err(error) => failure = Some(error.into()),
                }
            },
        );
        if let Some(failure) = failure {
            return Err(failure);
        }
        let search = search.map_err(|error| native_diagnostic("gts-substring-scan", error))?;
        Ok(GtsSubstringResult { search, matches })
    })
}

fn match_limit_diagnostic(limit: usize, memory: &mut Memory<'_, Resident>) -> RdfDiagnostic {
    RdfDiagnostic::try_error_with_memory(
        "gts-substring-match-limit",
        &format_args!("GTS substring matches exceed the batch ceiling of {limit} offsets"),
        memory,
    )
    .unwrap_or_else(RdfDiagnostic::from)
}

fn native_diagnostic(code: &'static str, error: impl NativeError + 'static) -> RdfDiagnostic {
    let mut resident = Resident;
    let mut memory = Memory::new(&mut resident);
    let result = (|| {
        RdfDiagnostic::try_error_with_memory(code, &error, &mut memory)?
            .with_native_cause(retain_native_cause(error)?, &mut memory)
    })();
    result.unwrap_or_else(RdfDiagnostic::from)
}

#[cfg(test)]
mod tests {
    use purrdf_gts::cose::{SigningKeyRef, composite};
    use purrdf_gts::v2::{
        BlobIndexes, BlobSegmentOptions, CompositeSigning, FrameCompression, HeldKey, ReadCapacity,
        ReadGraph, SubstringCoverage, SummaryLaw, ValueName, read, write_indexed_blob_segment,
    };

    use super::*;

    /// One signed image serves ordered exclusion and exact-match results,
    /// while the aggregate host output limit refuses the entire batch.
    #[test]
    fn signed_substring_batch_preserves_order_and_refuses_partial_matches() {
        let signer = composite::SigningKey::from_bytes(&[42; 64]).unwrap();
        let public_key = signer.verifying_key().to_bytes();
        let blob = b"kayakayak".repeat(128);
        let bytes = write_indexed_blob_segment(
            &blob,
            Vec::new(),
            BlobSegmentOptions {
                media_type: Some("text/plain"),
                compression: Some(FrameCompression::level(3).unwrap()),
                indexes: BlobIndexes::AllApplicable,
                law: SummaryLaw::ExclusionAttested,
                signers: &[SigningKeyRef::Composite(&signer)],
                signing: CompositeSigning::Deterministic,
                parity: false,
            },
        )
        .unwrap();
        let ReadGraph::Second(graph) = read(&bytes, ReadCapacity::default()).unwrap() else {
            panic!("expected signed generation 2 input");
        };
        let key_id = graph.signatures[0].checks[0].key_id;
        let trust = SignatureInputs::new(
            vec![key_id],
            vec![HeldKey {
                key_id,
                algorithm: 2,
                public_key: &public_key,
            }],
        );
        let target = SubstringTarget {
            segment: 0,
            position: 0,
            member: None,
            name: ValueName::of(&blob),
        };
        let requests = [b"yam".as_slice(), b"kayak", b"yak"].map(|literal| GtsSubstringRequest {
            target,
            literal,
            probe_limit: 3,
        });
        let mut limits = GtsReadLimits::DEFAULT;
        limits.encoded_input_bytes = bytes.len();
        let results =
            probe_gts_substrings(&bytes, b"audience", &requests, limits, &trust, 512).unwrap();
        let [negative, overlapping, suffixes] = results.as_slice() else {
            panic!("expected three results");
        };
        assert_eq!(negative.search.plan.signer, Some(key_id));
        assert_eq!(negative.search.coverage, SubstringCoverage::Excluded);
        assert_eq!(negative.body_bytes(), 0);
        assert!(
            overlapping
                .matches
                .iter()
                .copied()
                .eq((0..128).flat_map(|n| [9 * n, 9 * n + 4]))
        );
        assert!(
            suffixes
                .matches
                .iter()
                .copied()
                .eq((0..128).flat_map(|n| [9 * n + 2, 9 * n + 6]))
        );
        let refusal =
            probe_gts_substrings(&bytes, b"audience", &requests, limits, &trust, 511).unwrap_err();
        assert_eq!(refusal.code, "gts-substring-match-limit");
        limits.encoded_input_bytes -= 1;
        let refusal =
            probe_gts_substrings(&bytes, b"audience", &requests, limits, &trust, 512).unwrap_err();
        assert_eq!(refusal.code, "rdf-ir-gts-read-limit");
    }
}
