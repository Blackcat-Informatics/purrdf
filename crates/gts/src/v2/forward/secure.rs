// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::collections::TryReserveError;

use purrdf_hash::blake3;

use crate::v2::secure::{Access, Code, Evidence, ObjectIdentity, Observed, Policy};
use crate::v2::{ReadCapacity, ReadFailure, SignatureInputs};

use super::session::{EndEvent, EndOutput};
use super::{
    ContentFinding, Event, FrameFoldResult, OpenerState, PayloadVerdict, PointChanges,
    ResultCursor, SealNotice, SegmentOpener, StorageFinding, Stream, Tail,
};

/// Native forward-reader output bound to strict acceptance evidence.
#[derive(Debug)]
pub struct ForwardReadResult {
    point: Option<PointChanges>,
    item_limit: u64,
}

impl ForwardReadResult {
    /// The complete native stream-point projection from a fresh result cursor.
    #[must_use]
    pub const fn point(&self) -> Option<&PointChanges> {
        self.point.as_ref()
    }

    /// The item limit used by the stream that produced this point.
    #[must_use]
    pub const fn item_limit(&self) -> u64 {
        self.item_limit
    }
}

/// One forward observation and its same-session native stream point.
pub type ForwardObservation<'policy> = Observed<'policy, ForwardReadResult>;

/// One incremental reader and its exact-byte hash under a fixed acceptance policy.
/// Signer coverage uses two counters per required key in the current segment.
#[derive(Debug)]
pub struct SecureStream<'keys, 'policy> {
    stream: Option<Stream<'keys>>,
    hash: blake3::Hasher,
    length: u64,
    evidence: Evidence<'policy>,
    item_limit: u64,
    failed: bool,
}

impl<'keys, 'policy> SecureStream<'keys, 'policy> {
    /// Start a forward observation with explicit read capacity and signature inputs.
    #[must_use]
    pub fn new(
        limits: ReadCapacity,
        inputs: SignatureInputs<'keys>,
        sealing: Option<&'keys crate::v2::sealing::SealingInputs>,
        policy: Policy<'policy>,
    ) -> Self {
        let evidence = Evidence::new(policy);
        let stream = evidence.valid_policy.then(|| {
            let mut stream = Stream::with_inputs(limits, inputs, sealing);
            stream.omit_legacy_bytes();
            stream
        });
        Self {
            stream,
            hash: blake3::Hasher::new(),
            length: 0,
            evidence,
            item_limit: limits.items,
            failed: false,
        }
    }

    /// Consume the next consecutive fragment of the candidate.
    /// # Errors
    /// Returns the native read or allocation failure. A failed session cannot accept.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<(), ReadFailure> {
        if self.failed {
            return Err(ReadFailure::ForwardStopped);
        }
        self.failed = true;
        let length = self
            .length
            .checked_add(bytes.len() as u64)
            .ok_or(ReadFailure::ForwardInputTooLong)?;
        if let Some(stream) = &mut self.stream {
            let mut admission = Ok(());
            stream.feed(bytes, |event| {
                if admission.is_ok() {
                    match event {
                        Event::Opener(item) => admission = opener(&mut self.evidence, item),
                        Event::Fold(frame) => observe_frame(&mut self.evidence, &frame),
                        Event::FoldReplaced(frame) => replaced_frame(&mut self.evidence, &frame),
                        Event::Sealing(notice) => sealing(&mut self.evidence, notice),
                        Event::Opaque { .. } => self.evidence.damage(),
                        Event::Storage { finding, .. } => storage(&mut self.evidence, finding),
                        _ => {}
                    }
                }
            })?;
            admission?;
        }
        self.length = length;
        self.hash.update(bytes);
        self.failed = false;
        Ok(())
    }

    /// Record a terminal input failure and the requested byte count.
    pub fn read_failed(&mut self, length: u64) {
        if let Some(stream) = &mut self.stream {
            stream.read_failed(length);
        }
        self.failed = true;
    }

    /// Close the observation at this input point. A nonfinal point or unread
    /// suffix produces the P7 incomplete-input refusal.
    /// # Errors
    /// Returns a reader or allocation failure when the final projection cannot run.
    pub fn observe(mut self, end: bool) -> Result<ForwardObservation<'policy>, ReadFailure> {
        let identity = ObjectIdentity {
            length: self.length,
            digest: *self.hash.finalize().as_bytes(),
        };
        let access = Access::Forward {
            end: end && !self.failed,
        };
        let Some(stream) = self.stream else {
            return Ok(Observed::new(
                self.evidence.refuse(identity, access, Code::PolicyInvalid),
                ForwardReadResult {
                    point: None,
                    item_limit: self.item_limit,
                },
            ));
        };
        let refusal = if self.failed || !end {
            Some(Code::InputNotComplete)
        } else if stream.has_legacy_input() {
            Some(Code::ReadResultInvalid)
        } else {
            None
        };
        if let Some(code) = refusal {
            let point = stream.result_delta(end, &mut ResultCursor::default(), |_| {})?;
            let read_result = ForwardReadResult {
                point: Some(point),
                item_limit: self.item_limit,
            };
            return Ok(Observed::new(
                self.evidence.refuse(identity, access, code),
                read_result,
            ));
        }
        let mut admission = Ok(());
        let observed = stream.observe_end_with(&mut EndOutput::new(&mut |event| {
            if admission.is_ok() {
                match event {
                    EndEvent::Opener(item) => admission = opener(&mut self.evidence, item),
                    EndEvent::Frame(frame) => observe_frame(&mut self.evidence, &frame),
                    EndEvent::Sealing(notice) => sealing(&mut self.evidence, notice),
                    EndEvent::Storage(finding) => storage(&mut self.evidence, finding),
                    EndEvent::ItemFinding(item) => {
                        if item.classification.is_err() {
                            self.evidence.damage();
                        }
                    }
                    EndEvent::Replaced(frame) => replaced_frame(&mut self.evidence, &frame),
                    // Neither report field changes secure acceptance.
                    EndEvent::Profile(_)
                    | EndEvent::UncommittedTail(..)
                    | EndEvent::SegmentProgress(_)
                    | EndEvent::SegmentRecoveryRefusal(_) => {}
                }
            }
        }))?;
        admission?;
        for finding in observed.storage.into_iter().flatten() {
            storage(&mut self.evidence, finding);
        }
        let point = observed.point;
        let incomplete = !point.end || point.position != identity.length || point.tail.is_some();
        let observation = self.evidence.finish(
            identity,
            Access::Forward { end: point.end },
            point.file_end,
            point.left_out,
            point.visibility,
            incomplete.then_some(Code::InputNotComplete),
        )?;
        let point = stream.result_delta(true, &mut ResultCursor::default(), |_| {})?;
        let read_result = ForwardReadResult {
            point: Some(point),
            item_limit: self.item_limit,
        };
        Ok(Observed::new(observation, read_result))
    }
}

fn opener(evidence: &mut Evidence<'_>, item: SegmentOpener) -> Result<(), TryReserveError> {
    match item.preceding_damage {
        Some(Tail::Undelimitable { .. }) => evidence.damage(),
        Some(Tail::Torn { .. }) => evidence.gap(),
        _ => {}
    }
    evidence.open(
        item.segment,
        item.offset,
        matches!(item.state, OpenerState::Readable { .. }),
    )
}

fn storage(evidence: &mut Evidence<'_>, finding: StorageFinding) {
    if finding.problem.malformed() {
        evidence.damage();
    }
}

fn sealing(evidence: &mut Evidence<'_>, notice: SealNotice) {
    use crate::v2::sealing::KeyFindingReason;
    let damaged = match notice {
        SealNotice::ClearIndexLayout {
            canonical_header,
            earlier_indexes,
            ..
        } => {
            canonical_header.is_some()
                || (earlier_indexes && evidence.segment().is_some_and(|s| s.has_ordinary_index()))
        }
        SealNotice::Key { finding, .. } => {
            matches!(finding.reason, KeyFindingReason::Recipient { .. })
        }
    };
    if damaged {
        evidence.damage();
    }
}

/// Apply a replacement verdict to a frame already observed: it adds no
/// frame and no count, only the damage its new findings carry.
fn replaced_frame(evidence: &mut Evidence<'_>, frame: &FrameFoldResult) {
    if !frame_intact(frame) {
        evidence.damage();
    }
}

fn frame_intact(frame: &FrameFoldResult) -> bool {
    frame.checks.payload == PayloadVerdict::Verified
        && frame.findings.wire.is_none()
        && !matches!(
            frame.findings.content,
            Some(ContentFinding::Malformed(_) | ContentFinding::FormedCapacity(_))
        )
        && frame.findings.unit_mismatches == 0
        && !frame.findings.rebuild_not_run
}

fn observe_frame(evidence: &mut Evidence<'_>, frame: &FrameFoldResult) {
    let intact = frame_intact(frame);
    evidence.frame(
        frame.class,
        frame.checks.link,
        false,
        intact,
        &frame.signatures,
    );
    if let Some(segment) = evidence.segment() {
        segment.settled_frame(
            frame.checks.commit.is_some_and(|commit| commit.valid),
            frame.authenticated,
        );
    }
}
