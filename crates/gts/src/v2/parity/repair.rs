// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::{num::NonZeroU64, ops::Range};
use purrdf_lex::cbor::DecodeErrorKind;

use super::Digest;
use crate::v2::stored_reference::{DirectPayloads, Observed, ObservedPayload, SettledTargets};
use crate::v2::{
    Item, PayloadBudget, ReadFailure, SegmentCheckError,
    fields::{copy_bytes, push},
};

/// The reason a span cannot contribute to the repaired copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ParityRepairFailure {
    /// A stripe exceeds the erasure limit.
    TooManyErasures,
    /// A shard, overlapping run or predecessor failed verification.
    VerifyFailed,
}

pub(super) struct OriginalItem {
    pub(super) bytes: Range<usize>,
    pub(super) ordinary: Option<Digest>,
}

pub(super) struct Candidate {
    pub(super) offset: usize,
    pub(super) writes: Vec<Write>,
    pub(super) count: usize,
    pub(super) failure: Option<ParityRepairFailure>,
    touched: Vec<usize>,
}

impl Candidate {
    pub(super) fn new(offset: usize) -> Self {
        Self {
            offset,
            writes: Vec::new(),
            count: 0,
            failure: None,
            touched: Vec::new(),
        }
    }
}

pub(super) struct Write {
    pub(super) offset: usize,
    pub(super) bytes: Vec<u8>,
    pub(super) data: bool,
}

pub(super) struct SegmentInput<'a> {
    pub(super) original: &'a [u8],
    pub(super) items: &'a [OriginalItem],
    pub(super) opener: Digest,
    pub(super) registry: NonZeroU64,
    pub(super) nesting_depth: Option<usize>,
    /// The segment's direct payload store from the original read.
    pub(super) direct: &'a DirectPayloads<'a>,
}

#[derive(Default)]
struct Run {
    dependents: Vec<usize>,
}

enum RunResult {
    Failed,
    PreservedHead,
    /// The run's last ordinary identifier and how many ordinary frames the
    /// repaired bytes hold.
    Advanced(Digest, u64),
}

impl SegmentInput<'_> {
    pub(super) fn verify(
        &self,
        candidates: &mut [Candidate],
        budget: &mut PayloadBudget,
    ) -> Result<(), ReadFailure> {
        let mut touched = Vec::new();
        for (span, candidate) in candidates.iter().enumerate() {
            for write in &candidate.writes {
                if write.data {
                    push(
                        &mut touched,
                        (write.offset, write.offset + write.bytes.len(), span),
                    )?;
                }
            }
        }
        if touched.is_empty() {
            return Ok(());
        }
        touched.sort_unstable();
        // Every segment starts with its retained opener.
        let start = self.items[0].bytes.start;
        let end = self.items[self.items.len() - 1].bytes.end;
        let mut working = copy_bytes(&self.original[start..end])?;
        for candidate in candidates.iter() {
            for write in &candidate.writes {
                let offset = write.offset - start;
                working[offset..offset + write.bytes.len()].copy_from_slice(&write.bytes);
            }
        }
        let mut runs: Vec<Run> = Vec::new();
        let mut next = 0;
        let mut input_item = 0;
        let mut head = self.opener;
        let mut head_run: Option<usize> = None;
        let mut failed_since_head = false;
        // The ordinary frames of the original items before `input_item`.
        let mut ordinary_before = 0_u64;
        // Original targets stay usable outside every earlier run and before
        // the first run that changed the ordinary count, which moves every
        // later coordinate.
        let mut settled = SettledTargets::default();
        while let Some(&(patch, _, _)) = touched.get(next) {
            while self.items[input_item].bytes.end <= patch {
                if let Some(ordinary) = self.items[input_item].ordinary {
                    head = ordinary;
                    head_run = None;
                    failed_since_head = false;
                    ordinary_before += 1;
                }
                input_item += 1;
            }
            let index = runs.len();
            let begin = self.items[input_item].bytes.start;
            let run_position = ordinary_before;
            let (checked_end, checked) = self.walk(
                &working,
                budget,
                (begin, input_item, run_position),
                head,
                &settled,
            )?;
            while self.items[input_item].bytes.end < checked_end {
                ordinary_before += u64::from(self.items[input_item].ordinary.is_some());
                input_item += 1;
            }
            let limit = self.items[input_item].bytes.end;
            ordinary_before += u64::from(self.items[input_item].ordinary.is_some());
            input_item += 1;
            let repaired = match checked {
                RunResult::Advanced(_, count) => Some(count),
                RunResult::PreservedHead => Some(0),
                RunResult::Failed => None,
            };
            settled.record(
                run_position..ordinary_before,
                repaired == Some(ordinary_before - run_position),
            )?;
            let mut run = Run::default();
            for &(patch_start, patch_end, span) in &touched[next..] {
                if patch_start >= limit {
                    break;
                }
                let candidate = &mut candidates[span];
                if candidate.touched.last() != Some(&index) {
                    push(&mut candidate.touched, index)?;
                    push(&mut run.dependents, span)?;
                    if let Some(predecessor) = head_run {
                        push(&mut runs[predecessor].dependents, span)?;
                    }
                    if failed_since_head || matches!(checked, RunResult::Failed) {
                        candidate.failure = Some(ParityRepairFailure::VerifyFailed);
                    }
                }
                if patch_end > limit {
                    break;
                }
                next += 1;
            }
            match checked {
                RunResult::Advanced(ordinary, _) => {
                    head = ordinary;
                    head_run = Some(index);
                    failed_since_head = false;
                }
                RunResult::Failed => failed_since_head = true,
                RunResult::PreservedHead => {}
            }
            push(&mut runs, run)?;
        }

        let mut rejected = Vec::new();
        for (index, candidate) in candidates.iter().enumerate() {
            if candidate.failure.is_some() {
                push(&mut rejected, index)?;
            }
        }
        while let Some(span) = rejected.pop() {
            for run in core::mem::take(&mut candidates[span].touched) {
                for dependent in core::mem::take(&mut runs[run].dependents) {
                    let failure = &mut candidates[dependent].failure;
                    if failure.is_none() {
                        *failure = Some(ParityRepairFailure::VerifyFailed);
                        push(&mut rejected, dependent)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn walk(
        &self,
        working: &[u8],
        budget: &mut PayloadBudget,
        (begin, mut input_item, mut position): (usize, usize, u64),
        mut head: Digest,
        settled: &SettledTargets,
    ) -> Result<(usize, RunResult), ReadFailure> {
        let start = self.items[0].bytes.start;
        let mut run_targets = DirectPayloads::new(self.registry, position);
        let mut at = begin;
        let mut ordinary = None;
        let mut repaired = 0_u64;
        if input_item == 0 {
            let opener = &self.items[0].bytes;
            if working[..opener.len()] != self.original[opener.clone()] {
                return Ok((opener.end, RunResult::Failed));
            }
            return Ok((opener.end, RunResult::PreservedHead));
        }
        loop {
            let (item, examined) = self.nesting_depth.map_or_else(
                || Item::first_examined(&working[at - start..]),
                |depth| Item::first_examined_with_depth(&working[at - start..], depth),
            );
            let item = match item {
                Ok(Some(item)) => item,
                Ok(None) => return Ok((at, RunResult::Failed)),
                Err(error) => match error.kind() {
                    DecodeErrorKind::Malformed(_) | DecodeErrorKind::Truncated => {
                        return Ok((at + examined, RunResult::Failed));
                    }
                    DecodeErrorKind::Depth { limit } => {
                        return Err(ReadFailure::ItemDepth {
                            required: limit.saturating_add(1),
                            limit,
                            cause: error,
                        });
                    }
                    _ => return Err(ReadFailure::Framing(error)),
                },
            };
            at += item.bytes().len();
            let Some(frame) = item.frame().map_err(ReadFailure::Framing)? else {
                return Ok((at, RunResult::Failed));
            };
            let targets = run_targets.repair_view(self.direct, settled, position);
            let Some((link, payload)) = frame
                .check_repair(&head, self.registry, budget, &targets)
                .map_err(|error| ReadFailure::Segment(SegmentCheckError::Payload(error)))?
            else {
                return Ok((at, RunResult::Failed));
            };
            if let Some(identifier) = link.effective_identifier {
                run_targets
                    .record(
                        position,
                        &Observed {
                            envelope: &frame,
                            malformed: frame
                                .check_wire_with_link(link, self.registry)
                                .malformed
                                .is_some(),
                            link: link.state,
                            payload: ObservedPayload::of(&payload),
                        },
                    )
                    .map_err(|error| ReadFailure::Segment(SegmentCheckError::Payload(error)))?;
                position += 1;
                head = identifier;
                ordinary = Some(identifier);
                repaired += 1;
            }
            while self.items[input_item].bytes.end < at {
                input_item += 1;
            }
            if self.items[input_item].bytes.end == at {
                return Ok((
                    at,
                    ordinary.map_or(RunResult::PreservedHead, |identifier| {
                        RunResult::Advanced(identifier, repaired)
                    }),
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use core::num::NonZeroU64;

    use super::{Candidate, OriginalItem, ParityRepairFailure, RunResult, SegmentInput, Write};
    use crate::v2::stored_reference::{NO_PAYLOADS, NoTargets, SettledTargets};
    use crate::v2::{Header, Item, PayloadBudget, ReadCapacity, ReadFailure};

    #[test]
    fn rejection_propagates_to_a_run_using_the_rejected_repair_as_predecessor() {
        let intact = include_bytes!("../../../tests/fixtures/v2/P5/parity-base.bin");
        let first = Item::first(intact).unwrap().unwrap();
        let header = Header::decode(first).unwrap();
        let opener = header.identifier().unwrap();
        let registry = header.registry_version();
        let mut damaged = intact.to_vec();
        let mut at = first.bytes().len();
        let mut head = opener;
        let mut items = vec![OriginalItem {
            bytes: 0..at,
            ordinary: None,
        }];
        while let Some(item) = Item::first(&intact[at..]).unwrap() {
            let end = at + item.bytes().len();
            if items.len() <= 2 {
                damaged[end - 2] ^= 1;
            }
            let original = Item::first(&damaged[at..end]).unwrap().unwrap();
            let frame = original.frame().unwrap().unwrap();
            let ordinary = frame.check_link(&head, None, registry).effective_identifier;
            if let Some(identifier) = ordinary {
                head = identifier;
            }
            items.push(OriginalItem {
                bytes: at..end,
                ordinary,
            });
            at = end;
        }

        for failure in [None, Some(ParityRepairFailure::VerifyFailed)] {
            let mut candidates = [Candidate::new(0), Candidate::new(1)];
            for (candidate, item) in candidates.iter_mut().zip(&items[1..3]) {
                let offset = item.bytes.end - 2;
                candidate.writes.push(Write {
                    offset,
                    bytes: vec![intact[offset]],
                    data: true,
                });
            }
            candidates[0].failure = failure;
            SegmentInput {
                original: &damaged,
                items: &items,
                opener,
                registry,
                nesting_depth: None,
                direct: &NO_PAYLOADS,
            }
            .verify(
                &mut candidates,
                &mut PayloadBudget::new(ReadCapacity::default().payload),
            )
            .unwrap();
            assert_eq!(
                candidates.each_ref().map(|candidate| candidate.failure),
                [failure; 2]
            );
        }
    }

    /// Protects P5 section 7.2: after count-preserving runs an untouched
    /// original target between them still resolves, while a position inside a
    /// run, or at or after the first run that changed the ordinary count,
    /// does not.
    #[test]
    fn untouched_targets_between_count_preserving_runs_stay_reachable() {
        let mut settled = SettledTargets::default();
        settled.record(2..4, true).unwrap();
        settled.record(7..9, true).unwrap();
        for held in [0, 1, 4, 5, 6, 9, 10] {
            assert!(settled.holds(held), "{held} is outside every run");
        }
        for moved in [2, 3, 7, 8] {
            assert!(!settled.holds(moved), "{moved} lies inside a run");
        }
        settled.record(12..14, false).unwrap();
        assert!(settled.holds(11));
        for moved in [12, 13, 14, 20] {
            assert!(!settled.holds(moved), "{moved} may have shifted");
        }
    }

    #[test]
    fn repaired_item_framing_observes_the_body_nesting_limit() {
        let depth = 8;
        let mut working = vec![0];
        working.extend(std::iter::repeat_n(0x81, depth));
        working.push(0);
        let items = [
            OriginalItem {
                bytes: 0..1,
                ordinary: None,
            },
            OriginalItem {
                bytes: 1..working.len(),
                ordinary: None,
            },
        ];
        let mut budget = PayloadBudget::new(ReadCapacity::default().payload);
        let input = SegmentInput {
            original: &working,
            items: &items,
            opener: [0; 32],
            registry: NonZeroU64::MIN,
            // The scalar leaf stands one deeper than the arrays around it.
            nesting_depth: Some(depth + 1),
            direct: &NO_PAYLOADS,
        };
        assert!(matches!(
            input.walk(&working, &mut budget, (1, 1, 0), [0; 32], &SettledTargets::default()),
            Ok((end, RunResult::Failed)) if end == working.len()
        ));

        let input = SegmentInput {
            nesting_depth: Some(depth),
            ..input
        };
        let Err(error) = input.walk(
            &working,
            &mut budget,
            (1, 1, 0),
            [0; 32],
            &SettledTargets::default(),
        ) else {
            panic!("the adjacent repaired item must exceed its nesting limit");
        };
        assert!(matches!(
            error,
            ReadFailure::ItemDepth { required, limit, .. }
                if required == depth + 1 && limit == depth
        ));
    }

    #[test]
    fn rewalk_accepts_a_linked_parity_envelope_with_a_signature_list() {
        let bytes = include_bytes!("../../../tests/fixtures/v2/P1/parity-signature.bin");
        let first = Item::first(bytes).unwrap().unwrap();
        let header = Header::decode(first).unwrap();
        let mut head = header.identifier().unwrap();
        let registry = header.registry_version();
        let mut at = first.bytes().len();
        while at < 353 {
            let item = Item::first(&bytes[at..]).unwrap().unwrap();
            let frame = item.frame().unwrap().unwrap();
            head = frame
                .check_link(&head, None, registry)
                .effective_identifier
                .unwrap();
            at += item.bytes().len();
        }
        assert_eq!(at, 353);
        let item = Item::first(&bytes[at..]).unwrap().unwrap();
        let frame = item.frame().unwrap().unwrap();
        let mut budget = PayloadBudget::new(ReadCapacity::default().payload);
        assert!(
            frame
                .check_repair(&head, registry, &mut budget, &NoTargets)
                .unwrap()
                .is_some()
        );
    }

    /// P5 section 7.2 and P1 section 3.1a: a reference in a repair run verifies
    /// against its direct target, and a target whose envelope is ill-formed is
    /// `damaged`. With the target's empty signatures head changed to `a0`, the
    /// run of the whole segment fails at the reference, where the intact file
    /// checks. The producer's recorded `malformed` flag is what makes the
    /// reference fail.
    #[test]
    fn a_reference_to_an_ill_formed_target_fails_the_run_that_holds_it() {
        use crate::v2::LinkState;
        let intact =
            include_bytes!("../../../tests/fixtures/v2/P1/payload-reference.reference.bin");
        let first = Item::first(intact).unwrap().unwrap();
        let header = Header::decode(first).unwrap();
        let opener = header.identifier().unwrap();
        let registry = header.registry_version();
        // Each frame after the opener: its extent, the identifier before it and
        // the count of ordinary frames before it, as the reader chains them.
        let mut frames = Vec::new();
        let mut head = opener;
        let mut position = 0_u64;
        let mut at = first.bytes().len();
        while at < intact.len() {
            let item = Item::first(&intact[at..]).unwrap().unwrap();
            let end = at + item.bytes().len();
            frames.push((at, end, head, position));
            let link = item
                .frame()
                .unwrap()
                .unwrap()
                .check_link(&head, None, registry);
            if let Some(identifier) = link.effective_identifier {
                head = identifier;
                position += 1;
            }
            at = end;
        }
        // One run from frame `t` to the end of the segment. The walk records
        // each frame it checks, so a reference later in the run resolves
        // against the frame's recorded state, including its malformed flag.
        let run_from = |working: &[u8], t: usize| {
            let (start, _, head, position) = frames[t];
            let items = [
                OriginalItem {
                    bytes: 0..first.bytes().len(),
                    ordinary: None,
                },
                OriginalItem {
                    bytes: start..intact.len(),
                    ordinary: None,
                },
            ];
            let input = SegmentInput {
                original: intact,
                items: &items,
                opener,
                registry,
                nesting_depth: None,
                direct: &NO_PAYLOADS,
            };
            let mut budget = PayloadBudget::new(ReadCapacity::default().payload);
            input.walk(
                working,
                &mut budget,
                (start, 1, position),
                head,
                &SettledTargets::default(),
            )
        };

        // The whole segment is one run, so every reference resolves in it.
        let outcome = run_from(intact, 0);
        assert!(
            matches!(outcome, Ok((end, RunResult::Advanced(_, count)))
                if end == intact.len() && count == frames.len() as u64),
            "the intact segment must check, got {}",
            describe(&outcome)
        );

        let mut refused = Vec::new();
        for (t, &(start, end, head, _)) in frames.iter().enumerate() {
            if intact[end - 1] != 0x80 {
                continue;
            }
            let mut working = intact.to_vec();
            working[end - 1] = 0xa0;
            let frame = Item::first(&working[start..]).unwrap().unwrap();
            let frame = frame.frame().unwrap().unwrap();
            let link = frame.check_link(&head, None, registry);
            if link.state != LinkState::Linked
                || frame
                    .check_wire_with_link(link, registry)
                    .malformed
                    .is_none()
            {
                continue;
            }
            // The refusal lands at a reference after the target's own extent.
            if let Ok((at, RunResult::Failed)) = run_from(&working, 0)
                && at > end
            {
                refused.push(t);
            }
        }
        assert_eq!(
            refused.len(),
            1,
            "exactly one ill-formed target is referenced: {refused:?}"
        );
    }

    fn describe(outcome: &Result<(usize, RunResult), ReadFailure>) -> String {
        match outcome {
            Ok((end, RunResult::Failed)) => format!("failed at {end}"),
            Ok((end, RunResult::PreservedHead)) => format!("preserved head at {end}"),
            Ok((end, RunResult::Advanced(_, count))) => format!("advanced {count} at {end}"),
            Err(error) => format!("error {error:?}"),
        }
    }
}
