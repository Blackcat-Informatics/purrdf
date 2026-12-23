// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::collections::TryReserveError;

use crate::v2::{
    Authenticity, ContentError, FileEnd, FramingDamage, PayloadOutcome, RdfGraph, ReadError,
    ReadFailure, ReadGraph, ReadLimits, RebuildState, SignatureInputs, Visibility,
    forward::OpenerState, read_with_inputs,
};

use super::{Access, Code, Evidence, FrameClass, ObjectIdentity, Observed, Policy};

/// Native whole-reader output bound to strict acceptance evidence.
pub type WholeReadResult<'a> = Option<Result<ReadGraph<'a>, ReadError>>;

/// One whole-input observation and its same-session native read result.
pub type WholeObservation<'input, 'policy> = Observed<'policy, WholeReadResult<'input>>;

/// Read one whole candidate with caller-held verification keys and trust.
/// The graph and byte identity come from the same immutable input.
///
/// # Errors
/// Returns the native reader or allocation failure if observation cannot complete.
#[allow(
    clippy::result_large_err,
    reason = "preserve the native reader failure without allocating on the failure path"
)]
pub fn observe_whole<'input, 'policy>(
    bytes: &'input [u8],
    limits: ReadLimits,
    signatures: &SignatureInputs<'_>,
    sealing: Option<&'input crate::v2::sealing::SealingInputs>,
    policy: Policy<'policy>,
) -> Result<WholeObservation<'input, 'policy>, ReadError> {
    observe_input(bytes, limits, signatures, sealing, policy, Traversal::Whole)
}

#[derive(Clone, Copy, Debug)]
pub(in crate::v2) enum Traversal {
    Whole,
    // The caller must finish R21 after checking the private grant.
    DeferBundle,
}

#[expect(
    clippy::result_large_err,
    reason = "preserve the native reader failure"
)]
pub(in crate::v2) fn observe_input<'input, 'policy>(
    bytes: &'input [u8],
    limits: ReadLimits,
    signatures: &SignatureInputs<'_>,
    sealing: Option<&'input crate::v2::sealing::SealingInputs>,
    policy: Policy<'policy>,
    traversal: Traversal,
) -> Result<WholeObservation<'input, 'policy>, ReadError> {
    let identity = ObjectIdentity::of(bytes);
    let mut evidence = Evidence::new(policy);
    if !evidence.valid_policy {
        return Ok(Observed::new(
            evidence.refuse(identity, Access::Whole, Code::PolicyInvalid),
            None,
        ));
    }
    let admission = |cause: TryReserveError| ReadError {
        offset: bytes.len(),
        failure: cause.into(),
    };
    let read = match traversal {
        Traversal::Whole => read_with_inputs(bytes, limits, signatures, sealing),
        Traversal::DeferBundle => {
            crate::v2::read::bundle::read_carrier(bytes, limits, signatures, sealing)
        }
    };
    let (read_result, end, left_out, visibility, refusal) = match read {
        Ok(ReadGraph::Second(graph)) => {
            let incomplete = graph.item_refusal.is_some()
                || graph.framing_tail.is_some()
                || graph
                    .resynchronizations
                    .iter()
                    .any(|r| matches!(r.damage, Some(FramingDamage::TornTail { .. })));
            if !incomplete {
                observe_graph(&graph, &mut evidence).map_err(admission)?;
            }
            let result = (
                graph.end,
                graph.left_out,
                graph.visibility,
                incomplete.then_some(Code::InputNotComplete),
            );
            (
                Ok(ReadGraph::Second(graph)),
                result.0,
                result.1,
                result.2,
                result.3,
            )
        }
        Err(error) if matches!(error.failure, ReadFailure::Empty) && bytes.is_empty() => (
            Err(error),
            FileEnd::NoCommit,
            0,
            Visibility::default(),
            None,
        ),
        Ok(graph @ ReadGraph::First(_)) => (
            Ok(graph),
            FileEnd::NotRead,
            0,
            Visibility::default(),
            Some(Code::ReadResultInvalid),
        ),
        Err(error) if incomplete_read(&error.failure) => (
            Err(error),
            FileEnd::NotRead,
            0,
            Visibility::default(),
            Some(Code::InputNotComplete),
        ),
        Err(error) => return Err(error),
    };
    let observation = evidence
        .finish(identity, Access::Whole, end, left_out, visibility, refusal)
        .map_err(admission)?;
    Ok(Observed::new(observation, Some(read_result)))
}

fn incomplete_read(failure: &ReadFailure) -> bool {
    match failure {
        ReadFailure::ItemCapacity { .. } | ReadFailure::Generation(_) => true,
        ReadFailure::Framing(cause) => matches!(
            cause.kind(),
            purrdf_lex::cbor::DecodeErrorKind::Malformed(_)
                | purrdf_lex::cbor::DecodeErrorKind::Truncated
        ),
        _ => false,
    }
}

fn integrity_failure(failure: &ReadFailure) -> bool {
    matches!(
        failure,
        ReadFailure::Wire(_)
            | ReadFailure::Classification(_)
            | ReadFailure::Content(ContentError::Malformed(_) | ContentError::FormedCapacity(_))
            | ReadFailure::BlobDigest
    )
}

fn observe_graph(graph: &RdfGraph<'_>, evidence: &mut Evidence<'_>) -> Result<(), TryReserveError> {
    let count = graph.own_segments().len() + graph.skipped_segments.len();
    let mut damaged = Vec::new();
    // Late rebuild and reference processing can report a finding against an
    // earlier segment. Allocate its flags only when such damage is present.
    let mut mark = |ordinal: usize| -> Result<(), TryReserveError> {
        if damaged.is_empty() {
            damaged.try_reserve_exact(count)?;
            damaged.resize(count, false);
        }
        damaged[ordinal] = true;
        Ok(())
    };
    for offset in graph
        .frame_failures
        .iter()
        .filter(|f| integrity_failure(&f.failure))
        .map(|f| f.offset)
        .chain(
            graph
                .index_checks
                .iter()
                .filter(|i| i.prefix.as_ref().is_err_and(integrity_failure))
                .map(|i| i.offset),
        )
        .chain(
            graph
                .rebuilds
                .iter()
                .filter(|r| {
                    matches!(
                        r.state,
                        RebuildState::Refused { .. }
                            | RebuildState::BlobDigest
                            | RebuildState::BlobLength
                    )
                })
                .map(|r| r.offset),
        )
    {
        let at = graph
            .frame_wire
            .binary_search_by_key(&offset, |frame| frame.offset);
        if at.is_ok_and(|at| graph.frame_wire[at].class != FrameClass::Transparent)
            && let Some(ordinal) = graph.segment_at_offset(offset)
        {
            mark(ordinal)?;
        }
    }
    for offset in graph
        .opaque_items
        .iter()
        .filter(|f| integrity_failure(&f.failure))
        .map(|f| f.offset)
        .chain(
            graph
                .index_storage_findings
                .iter()
                .filter(|f| f.problem.malformed())
                .map(|f| f.offset),
        )
        .chain(graph.parity_recoveries.iter().map(|r| r.offset))
        .chain(
            graph
                .sealed_canonical_headers
                .iter()
                .map(|&(_, offset)| offset),
        )
        .chain(
            graph
                .resynchronizations
                .iter()
                .filter_map(|r| match r.damage {
                    Some(FramingDamage::Undelimitable { offset, .. }) => Some(offset),
                    _ => None,
                }),
        )
    {
        if let Some(ordinal) = graph.segment_at_offset(offset) {
            mark(ordinal)?;
        }
    }
    for &(ordinal, finding) in &graph.key_findings {
        if matches!(
            finding.reason,
            crate::v2::sealing::KeyFindingReason::Recipient { .. }
        ) {
            mark(usize::try_from(ordinal).expect("a whole segment starts within the input slice"))?;
        }
    }

    let mut frames = graph.frame_wire.iter().peekable();
    let mut signed = graph.signatures.iter().peekable();
    let mut summaries = graph
        .segment_authentication
        .iter()
        .zip(&graph.segment_durability)
        .peekable();
    let mut extents = graph.segments_with_extents();
    for index in 0..count {
        let ordinal = index as u64;
        let Some(extent) = extents.next().filter(|s| s.ordinal == ordinal) else {
            evidence.gap();
            return Ok(());
        };
        let intact = extent.opener.is_some_and(OpenerState::current)
            && !damaged.get(index).copied().unwrap_or(false);
        evidence.open(ordinal, extent.bytes.start as u64, intact)?;
        if let Some((auth, dur)) = summaries.next_if(|(auth, _)| auth.segment == ordinal)
            && let Some(segment) = evidence.segment()
        {
            segment.summaries(
                dur.committed_frames,
                auth.authenticated_frames,
                auth.authenticity == Authenticity::Authenticated,
            );
        }
        while let Some(frame) = frames.next_if(|f| f.segment == ordinal) {
            let signatures = signed
                .next_if(|s| s.offset == frame.offset)
                .map_or(&[][..], |s| s.checks.as_slice());
            evidence.frame(
                frame.class,
                frame.link,
                frame.detached,
                !frame.malformed && frame.payload == PayloadOutcome::Verified,
                signatures,
            );
        }
    }
    Ok(())
}
