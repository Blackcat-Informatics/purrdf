// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Shared host boundary for batched whole-read GTS substring search.

use core::ops::ControlFlow;

use purrdf_gts::reader::{GtsReadLimitError, GtsReadLimits};
use purrdf_gts::v2::{
    SignatureInputs, SubstringCoverage, SubstringPlan, SubstringPlanBatchError, SubstringProbe,
    SubstringSearch, SubstringTarget, SubstringVisit, WholeSubstringRead,
};
use purrdf_hash::error::NativeError;
use purrdf_lex::allocation::{Memory, Resident, retain_native_cause};

use crate::RdfDiagnostic;
use crate::gts::authenticated::policy_error;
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

/// Search one logical byte stream built from the given occurrence order.
#[derive(Clone, Copy, Debug)]
pub struct GtsJoinedSubstringRequest<'a> {
    /// Exact occurrences in logical order, including repeated targets.
    pub targets: &'a [SubstringTarget],
    /// Literal octets to match, with no text conversion.
    pub literal: &'a [u8],
}

/// Caller-supplied ceilings for a whole-input substring batch.
#[derive(Clone, Copy, Debug)]
pub struct GtsSubstringBatchLimits {
    /// Maximum number of requests and result records, including unavailable targets.
    pub max_requests: usize,
    /// Maximum number of exact offsets across the batch.
    pub max_matches: usize,
}

impl GtsSubstringBatchLimits {
    /// Admit a request collection before converting its rows.
    ///
    /// # Errors
    /// Returns a request-limit diagnostic if the count exceeds the ceiling.
    pub fn admit_requests(self, count: usize) -> Result<(), RdfDiagnostic> {
        let max_requests = self.max_requests;
        if count > max_requests {
            let mut resident = Resident;
            return Err(policy_error(
                &mut Memory::new(&mut resident),
                "gts-substring-request-limit",
                format_args!(
                    "GTS substring batch has {count} requests and exceeds its ceiling of {max_requests}"
                ),
            ));
        }
        Ok(())
    }
}

/// Admit the encoded length before transferring a GTS substring input.
///
/// # Errors
/// Returns the read-limit diagnostic if the image exceeds the encoded ceiling.
pub fn admit_gts_substring_input(
    encoded_bytes: usize,
    limits: GtsReadLimits,
) -> Result<(), RdfDiagnostic> {
    if encoded_bytes > limits.encoded_input_bytes {
        return Err(read_limit_failure(GtsReadLimitError::input(
            encoded_bytes,
            limits,
        )));
    }
    Ok(())
}

/// Charge a joined request's occurrences before extracting its coordinates.
///
/// Start the counter with the read's item limit. Repeated and unavailable
/// occurrences each occupy one entry.
/// # Errors
/// Returns an occurrence-limit diagnostic without updating the counter if
/// the request exceeds the remaining slots.
pub fn admit_gts_joined_substring_occurrences(
    remaining: &mut usize,
    count: usize,
) -> Result<(), RdfDiagnostic> {
    let Some(left) = remaining.checked_sub(count) else {
        let mut resident = Resident;
        return Err(policy_error(
            &mut Memory::new(&mut resident),
            "gts-substring-occurrence-limit",
            format_args!(
                "GTS joined substring request has {count} occurrences and only {remaining} fit under the item ceiling"
            ),
        ));
    };
    *remaining = left;
    Ok(())
}

/// Selection, coverage and exact hit offsets for one request.
#[derive(Debug)]
pub struct GtsSubstringResult {
    /// Native selection and exact coverage.
    pub search: SubstringSearch,
    /// Zero-based decoded byte offsets in ascending order, including overlaps.
    pub matches: Vec<u64>,
}

/// Exact match offsets in a caller-ordered logical stream.
#[derive(Debug)]
pub struct GtsJoinedSubstringResult {
    /// Decoded bytes inspected, or `None` if a requested occurrence is unavailable.
    pub scanned_bytes: Option<u128>,
    /// Zero-based logical offsets in ascending order, including overlaps.
    pub matches: Vec<u128>,
}

impl GtsSubstringResult {
    /// Stable host label of the native probe decision.
    #[must_use]
    pub const fn decision(&self) -> &'static str {
        self.search.plan.decision.as_str()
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

/// Admit a plan-only substring batch before transferring its input.
///
/// # Errors
/// Returns a diagnostic when the number of probes exceeds the read's item ceiling.
pub fn admit_gts_substring_probes(
    count: usize,
    limits: GtsReadLimits,
) -> Result<(), RdfDiagnostic> {
    WholeSubstringRead::admit_probe_count(count, limits.items as u64).map_err(plan_batch_diagnostic)
}

/// Probe ordered occurrences of one literal against a completed GTS read.
///
/// The item ceiling counts each request. The output ceiling counts the
/// encoded probe decisions under P7 §3.9d and accepts an exact fit.
/// # Errors
/// Returns a read, item, encoded output, or allocation diagnostic. A refusal
/// yields no partial result.
pub fn probe_gts_substring_plans(
    bytes: &[u8],
    audience: &[u8],
    probes: &[SubstringProbe],
    literal: &[u8],
    limits: GtsReadLimits,
    signatures: &SignatureInputs<'_>,
    output_limit: u64,
) -> Result<Vec<SubstringPlan>, RdfDiagnostic> {
    admit_gts_substring_probes(probes.len(), limits)?;
    read_image(bytes, audience, limits, signatures)?
        .probe_plans(probes, audience, literal, output_limit)
        .map_err(plan_batch_diagnostic)
}

fn plan_batch_diagnostic(error: SubstringPlanBatchError) -> RdfDiagnostic {
    let code = if matches!(error, SubstringPlanBatchError::Allocation(_)) {
        "gts-substring-plan-allocation"
    } else {
        "gts-substring-plan-limit"
    };
    native_diagnostic(code, error)
}

/// Search a batch in request order using one completed read of the immutable
/// input and the caller's audience and signature inputs.
///
/// The host read limits bound the complete encoded input and the shared GTS
/// read. The aggregate decoded byte limit also bounds the total body bytes
/// submitted to exact matchers across the batch, counting repeated scans.
/// The request limit bounds the result count before the input is read. The
/// match limit bounds all emitted offsets. An admitted empty batch still
/// reads the input.
///
/// # Errors
/// Returns a read, allocation or batch limit diagnostic. On an error no
/// partial batch is returned.
pub fn probe_gts_substrings(
    bytes: &[u8],
    audience: &[u8],
    requests: &[GtsSubstringRequest<'_>],
    limits: GtsReadLimits,
    signatures: &SignatureInputs<'_>,
    batch_limits: GtsSubstringBatchLimits,
) -> Result<Vec<GtsSubstringResult>, RdfDiagnostic> {
    batch_limits.admit_requests(requests.len())?;
    let read = read_image(bytes, audience, limits, signatures)?;
    let mut resident = Resident;
    let mut memory = Memory::new(&mut resident);
    let mut budget = SearchBudget::new(limits.total_decoded_bytes, batch_limits.max_matches);
    memory.try_map(requests.iter(), |request, memory| {
        let mut matches = Vec::new();
        let search = read
            .search_visiting(
                request.target,
                audience,
                request.literal,
                request.probe_limit,
                |event| budget.visit(event, &mut matches, memory),
            )
            .map_err(|error| native_diagnostic("gts-substring-scan", error))?;
        match search {
            ControlFlow::Continue(search) => Ok(GtsSubstringResult { search, matches }),
            ControlFlow::Break(error) => Err(error),
        }
    })
}

/// Search joined occurrence streams in request order using one completed read.
///
/// Each request defines an independent stream. Adjacent pack members are
/// joined only when they appear consecutively in the request. Missing
/// occurrences produce an incomplete result with no offsets. The caller
/// authenticates the audience and supplies the ordered occurrences.
///
/// The read's item limit bounds all occurrence entries across requests.
/// The decoded-byte limit also bounds the total bytes inspected by the
/// matchers, counting repeated scans. The batch limit bounds the total
/// number of result records and offsets. Exact fit succeeds.
/// # Errors
/// Returns a read, allocation or batch limit diagnostic. On error no
/// partial batch is returned.
pub fn search_gts_joined_substrings(
    bytes: &[u8],
    audience: &[u8],
    requests: &[GtsJoinedSubstringRequest<'_>],
    limits: GtsReadLimits,
    signatures: &SignatureInputs<'_>,
    batch_limits: GtsSubstringBatchLimits,
) -> Result<Vec<GtsJoinedSubstringResult>, RdfDiagnostic> {
    batch_limits.admit_requests(requests.len())?;
    let mut remaining_occurrences = limits.items;
    for request in requests {
        admit_gts_joined_substring_occurrences(&mut remaining_occurrences, request.targets.len())?;
    }
    let read = read_image(bytes, audience, limits, signatures)?;
    let mut resident = Resident;
    let mut memory = Memory::new(&mut resident);
    let mut budget = SearchBudget::new(limits.total_decoded_bytes, batch_limits.max_matches);
    memory.try_map(requests.iter(), |request, memory| {
        let mut matches = Vec::new();
        let search = read
            .search_joined_visiting(request.targets, audience, request.literal, |event| {
                budget.visit(event, &mut matches, memory)
            })
            .map_err(|error| native_diagnostic("gts-substring-scan", error))?;
        match search {
            ControlFlow::Continue(scanned_bytes) => Ok(GtsJoinedSubstringResult {
                scanned_bytes,
                matches,
            }),
            ControlFlow::Break(error) => Err(error),
        }
    })
}

fn read_image<'a>(
    bytes: &'a [u8],
    audience: &'a [u8],
    limits: GtsReadLimits,
    signatures: &SignatureInputs<'_>,
) -> Result<WholeSubstringRead<'a>, RdfDiagnostic> {
    admit_gts_substring_input(bytes.len(), limits)?;
    WholeSubstringRead::read(
        bytes,
        authenticated_gts_read_limits_v1(limits),
        signatures,
        audience,
    )
    .map_err(|error| native_diagnostic("gts-substring-read", error))
}

pub(super) struct SearchBudget {
    max_bytes: usize,
    remaining_bytes: u128,
    max_matches: usize,
    remaining_matches: usize,
}

impl SearchBudget {
    pub(super) const fn new(max_bytes: usize, max_matches: usize) -> Self {
        Self {
            max_bytes,
            remaining_bytes: max_bytes as u128,
            max_matches,
            remaining_matches: max_matches,
        }
    }

    pub(super) fn visit<N: Into<u128>>(
        &mut self,
        event: SubstringVisit<N>,
        matches: &mut Vec<N>,
        memory: &mut Memory<'_, Resident>,
    ) -> ControlFlow<RdfDiagnostic> {
        match event {
            SubstringVisit::Body(bytes) => {
                let Some(left) = self.remaining_bytes.checked_sub(bytes.into()) else {
                    return ControlFlow::Break(policy_error(
                        memory,
                        "gts-substring-scan-limit",
                        format_args!(
                            "GTS substring scans exceed the batch ceiling of {} bytes",
                            self.max_bytes
                        ),
                    ));
                };
                self.remaining_bytes = left;
            }
            SubstringVisit::Match(offset) => {
                let Some(left) = self.remaining_matches.checked_sub(1) else {
                    return ControlFlow::Break(policy_error(
                        memory,
                        "gts-substring-match-limit",
                        format_args!(
                            "GTS substring matches exceed the batch ceiling of {} offsets",
                            self.max_matches
                        ),
                    ));
                };
                if let Err(error) = memory.push(matches, offset) {
                    return ControlFlow::Break(error.into());
                }
                self.remaining_matches = left;
            }
        }
        ControlFlow::Continue(())
    }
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
    use std::num::NonZeroUsize;

    use purrdf_gts::cose::{SigningKeyRef, composite};
    use purrdf_gts::v2::{
        BlobIndexes, BlobSegmentOptions, CompositeSigning, FrameCompression, HeldKey, PackMember,
        ReadCapacity, ReadGraph, SegmentWriter, SubstringCoverage, SummaryLaw, ValueName, read,
        write_indexed_blob_segment,
    };

    use super::*;

    /// The host batch preserves stream boundaries and occurrence order, and an exceeded
    /// resource ceiling refuses the batch without returning earlier results.
    #[test]
    fn joined_substring_batches_keep_logical_offsets_and_enforce_aggregate_limits() {
        let mut writer = SegmentWriter::new(Vec::new()).unwrap();
        writer
            .add_pack(
                &[
                    PackMember::Chunk(b"y"),
                    PackMember::Chunk(b"a"),
                    PackMember::Chunk(b"k"),
                ],
                NonZeroUsize::new(3).unwrap(),
            )
            .unwrap();
        writer.add_commit().unwrap();
        let image = writer.into_inner();
        let limits = GtsReadLimits::DEFAULT;
        let audience = b"attachments";
        let signatures = SignatureInputs::default();
        let checked = read_image(&image, audience, limits, &signatures).unwrap();
        let [first, second, third] = checked.occurrences(audience).collect::<Vec<_>>()[..] else {
            panic!("expected three verified chunks");
        };
        let missing = SubstringTarget {
            member: Some(3),
            ..first
        };
        let repeated = [first, second, third, first, second, third];
        let requests = [
            GtsJoinedSubstringRequest {
                targets: &[first, second],
                literal: b"yak",
            },
            GtsJoinedSubstringRequest {
                targets: &[missing],
                literal: b"yak",
            },
            GtsJoinedSubstringRequest {
                targets: &repeated,
                literal: b"yak",
            },
            GtsJoinedSubstringRequest {
                targets: &[third],
                literal: b"yak",
            },
        ];
        let batch = GtsSubstringBatchLimits {
            max_requests: requests.len(),
            max_matches: 2,
        };
        let run = |image: &[u8], requests: &[GtsJoinedSubstringRequest<'_>], limits, batch| {
            search_gts_joined_substrings(image, audience, requests, limits, &signatures, batch)
        };
        let results = run(&image, &requests, limits, batch).unwrap();
        let [left, unavailable, joined, right] = results.as_slice() else {
            panic!("one result per request");
        };
        assert_eq!(left.scanned_bytes, Some(0));
        assert_eq!(left.matches, []);
        assert_eq!(unavailable.scanned_bytes, None);
        assert_eq!(unavailable.matches, []);
        assert_eq!(joined.scanned_bytes, Some(6));
        assert_eq!(joined.matches, [0, 3]);
        assert_eq!(right.scanned_bytes, Some(0));
        assert_eq!(right.matches, []);
        let hits = [
            GtsJoinedSubstringRequest {
                targets: &repeated[..3],
                literal: b"yak",
            },
            GtsJoinedSubstringRequest {
                targets: &[second, third, first],
                literal: b"aky",
            },
        ];
        let short_output = GtsSubstringBatchLimits {
            max_matches: 1,
            ..batch
        };
        let short_occurrences = GtsReadLimits { items: 5, ..limits };
        let exact_occurrences = GtsReadLimits { items: 6, ..limits };
        for request in &hits {
            let single = run(
                &image,
                std::slice::from_ref(request),
                short_occurrences,
                short_output,
            )
            .unwrap();
            assert_eq!(single[0].matches, [0]);
        }
        let combined = run(&image, &hits, exact_occurrences, batch).unwrap();
        for result in combined {
            assert_eq!(result.matches, [0]);
        }
        assert_eq!(
            run(&image, &hits, exact_occurrences, short_output)
                .unwrap_err()
                .code,
            "gts-substring-match-limit"
        );
        assert_eq!(
            run(&[], &hits, short_occurrences, batch).unwrap_err().code,
            "gts-substring-occurrence-limit"
        );

        let targets = vec![first; 2048];
        let scanned = [GtsJoinedSubstringRequest {
            targets: &targets,
            literal: b"zz",
        }; 2];
        let exact_scan = GtsReadLimits {
            total_decoded_bytes: 4096,
            ..limits
        };
        let results = run(&image, &scanned, exact_scan, batch).unwrap();
        assert_eq!(
            results
                .iter()
                .map(|result| result.scanned_bytes)
                .collect::<Vec<_>>(),
            [Some(2048); 2]
        );
        let short_scan = GtsReadLimits {
            total_decoded_bytes: 4095,
            ..limits
        };
        assert_eq!(
            run(&image, &scanned, short_scan, batch).unwrap_err().code,
            "gts-substring-scan-limit"
        );
    }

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
        let batch = GtsSubstringBatchLimits {
            max_requests: 33,
            max_matches: 512,
        };
        let probe = |requests: &[GtsSubstringRequest<'_>], limits, batch_limits| {
            probe_gts_substrings(&bytes, b"audience", requests, limits, &trust, batch_limits)
        };
        let results = probe(&requests, limits, batch).unwrap();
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
        let refusal = probe(
            &requests,
            limits,
            GtsSubstringBatchLimits {
                max_matches: 511,
                ..batch
            },
        )
        .unwrap_err();
        assert_eq!(refusal.code, "gts-substring-match-limit");
        limits.total_decoded_bytes = 32 * blob.len();
        let repeated = [GtsSubstringRequest {
            target,
            literal: b"plain",
            probe_limit: 0,
        }; 33];
        let no_matches = GtsSubstringBatchLimits {
            max_matches: 0,
            ..batch
        };
        let results = probe(&repeated[..32], limits, no_matches).unwrap();
        assert!(results.iter().all(|result| result.matches.is_empty()));
        let refusal = probe(&repeated, limits, no_matches).unwrap_err();
        assert_eq!(refusal.code, "gts-substring-scan-limit");
        limits.encoded_input_bytes -= 1;
        let refusal = probe(&requests, limits, batch).unwrap_err();
        assert_eq!(refusal.code, "rdf-ir-gts-read-limit");
    }

    /// Unavailable targets consume neither body bytes nor offsets. They still
    /// occupy result records and are counted before the image is read.
    #[test]
    fn the_request_limit_counts_unavailable_targets_before_reading() {
        let image = SegmentWriter::new(Vec::new()).unwrap().into_inner();
        let missing = GtsSubstringRequest {
            target: SubstringTarget {
                segment: 0,
                position: u64::MAX,
                member: None,
                name: ValueName::of(b""),
            },
            literal: b"absent",
            probe_limit: 0,
        };
        let requests = [missing; 2];
        let probe = |image: &[u8], requests: &[GtsSubstringRequest<'_>]| {
            probe_gts_substrings(
                image,
                b"audience",
                requests,
                GtsReadLimits::DEFAULT,
                &SignatureInputs::default(),
                GtsSubstringBatchLimits {
                    max_requests: 1,
                    max_matches: 0,
                },
            )
        };
        let results = probe(&image, &requests[..1]).unwrap();
        let [result] = results.as_slice() else {
            panic!("the exact-fit request returns one result");
        };
        assert_eq!(result.search.coverage, SubstringCoverage::Incomplete);
        assert_eq!(result.matches, []);
        assert_eq!(
            probe(&[], &requests).unwrap_err().code,
            "gts-substring-request-limit"
        );
    }
}
