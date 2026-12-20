// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Candidate scans of adjacent opaque items at the declared input end.

use super::{
    CompleteRun, EndBudgets, EndChain, EndEvent, EndExtent, EndOutput, EndRecovery, Event, Header,
    Item, KeptItem, KeptPrefix, PayloadBudget, ReadFailure, RecordHasher, Recovered,
    RecoveryFinding, ResyncReach, Resynchronization, ScanError, SegmentRecoveryRefusal, Stream,
    Tail, observed_item, opaque_classification, opaque_item, projection_suffix, recovery_damage,
    scan_result_run,
};
use crate::v2::fields::copy_bytes;
use crate::v2::header::ResyncScan;
use std::sync::Arc;

struct HeldRecovery<'a> {
    bytes_before: &'a [u8],
    failed_offset: u64,
    failed_bytes: &'a [u8],
    position: u64,
    candidate: Result<(u64, Recovered), ScanError>,
}

impl Stream<'_> {
    pub(super) fn probe_end_run(
        &self,
        run: &CompleteRun,
        (failed, failed_past, preceding): (&KeptPrefix, &RecordHasher, Option<&KeptItem>),
        following: &KeptPrefix,
        previous_heals: bool,
        budget: &mut PayloadBudget,
        output: &mut EndOutput<'_>,
    ) -> Result<Option<EndRecovery>, ReadFailure> {
        let read_failure = self
            .stop
            .filter(|tail| matches!(tail, Tail::ReadFailed { .. }));
        let end = output.end && read_failure.is_none();
        let terminal = end || read_failure.is_some();
        let Some((failed_bytes, (after, cutoff))) = failed
            .whole()
            .zip(projection_suffix(run, following, terminal))
        else {
            return Ok(None);
        };
        let (start, before, past) =
            self.scan_prefix(failed, failed_past, preceding, previous_heals);
        let scan = scan_result_run(
            run,
            (start, [before, failed_bytes, after], past),
            cutoff,
            terminal,
            budget,
        );
        let held = if end
            && !run.needs_witness()
            && after.len() <= crate::v2::RESYNC_MAX_BYTES
            && matches!(scan, Ok((at, None)) if at >= failed.end())
        {
            self.scan_adjacent_opaque((failed, failed_past), after, budget)?
        } else {
            None
        };
        let held_prefix = held.as_ref().map(|held| {
            (
                held.bytes_before,
                held.failed_offset,
                held.failed_bytes,
                held.position,
            )
        });
        let scan = held.map_or(scan, |held| {
            held.candidate.map(|(at, candidate)| (at, Some(candidate)))
        });
        match scan {
            Ok((_, None)) => Ok(None),
            Err(ScanError::Capacity { at, count }) => {
                let refusal = if let Some((_, _, _, position)) = held_prefix {
                    self.segment.as_ref().map(|segment| SegmentRecoveryRefusal {
                        segment: segment.ordinal,
                        position,
                        offset: at,
                        count,
                    })
                } else if self.complete_loss.is_some() {
                    self.placed_complete_recovery_refusal(failed, at, count)
                } else {
                    self.placed_recovery_refusal(failed.start(), at, count)
                };
                if let Some(refusal) = refusal {
                    (output.deliver)(EndEvent::SegmentRecoveryRefusal(refusal));
                }
                Ok(Some(EndRecovery {
                    finding: RecoveryFinding::Capacity { offset: at, count },
                    projection: None,
                }))
            }
            Err(ScanError::Reserve(cause)) => Err(cause.into()),
            Err(ScanError::Frame(cause)) => Err(ReadFailure::Framing(cause)),
            Ok((at, Some(recovered))) => {
                let encoded = &recovered.bytes[..recovered.length];
                let item = Item::first(encoded)
                    .map_err(ReadFailure::Framing)?
                    .ok_or(ReadFailure::Empty)?;
                let header = Header::decode_resync(item).map_err(ReadFailure::Wire)?;
                let resync = Resynchronization::read(
                    header,
                    recovered.start,
                    ResyncReach::Scanned,
                    (&recovered.past, self.origin == 0),
                    self.limits.payload.decoded_bytes_per_read,
                )
                .ok_or(ReadFailure::MissingContent)?;
                let (offset, damaged_bytes) = held_prefix.map_or_else(
                    || (failed.start(), failed_bytes),
                    |(_, offset, bytes, _)| (offset, bytes),
                );
                let length = recovered.start.saturating_sub(offset);
                let damage = recovery_damage(damaged_bytes, offset, length)?;
                let opener = recovered.start;
                let mut projection = Stream::with_shared_signatures(
                    self.limits,
                    Arc::clone(&self.context.signatures),
                    self.context.sealing,
                    self.context.decode_errors,
                    self.context.work.clone(),
                )
                .with_nesting_depth(self.nesting_depth);
                projection.readers = self.readers;
                projection.origin = self.origin;
                projection.context.failures = self.context.failures.try_clone()?;
                projection.context.selection = output.selection;
                projection.context.payload = budget.clone();
                projection.context.formed = self.context.formed.clone();
                projection.context.values = self.context.values.suffix();
                projection.observed = self.limits.items - run.remaining_items();
                projection.next_ordinal = self.next_ordinal;
                projection.left_out = self.left_out;
                projection.context.visibility = self.context.visibility;
                let mut previous = self.previous_link();
                if let Some(segment) = &self.segment {
                    let retains_pending = self.pending.is_some()
                        && self
                            .previous
                            .as_ref()
                            .is_some_and(|previous| previous.prefix.start() < failed.start());
                    let storage = if let Some((before, _, _, _)) = held_prefix {
                        let mut scope = segment.end_chain()?;
                        projection.left_out += retain_before_recovery(
                            &mut scope,
                            failed,
                            before,
                            self.span_in_flight,
                            output,
                        )?;
                        projection.context.visibility.settle(&scope.authentication);
                        scope.project_progress(output, damage);
                        output.uncommitted_tail(scope.ordinal, &scope.chain);
                        scope.storage.findings()
                    } else if retains_pending {
                        let mut scope = segment.end_chain()?;
                        let mut credit = projection.context.work.projection();
                        let mut end = EndBudgets {
                            sealing: self.context.sealing,
                            cryptographic: &mut credit,
                            failures: projection.context.failures.try_clone()?,
                            payload: &mut projection.context.payload,
                            decode_errors: projection.context.decode_errors,
                            formed: projection.context.formed.clone(),
                            values: self.context.values.suffix(),
                            visibility: projection.context.visibility,
                            skipped_registry: None,
                            output: output.nested(true),
                        };
                        projection.left_out += scope.settle_pending(
                            self.pending.as_ref(),
                            self.previous.as_ref(),
                            None,
                            &mut end,
                            &self.context.signatures,
                        )?;
                        projection.context.failures = end.failures;
                        let spent = end.cryptographic.spent()?;
                        projection.context.work.resume(spent)?;
                        projection.context.formed = end.formed;
                        projection.context.values = end.values;
                        projection.context.visibility = end.visibility;
                        projection.context.visibility.settle(&scope.authentication);
                        previous = Some((*scope.chain.head(), scope.lineage_ordinal));
                        scope.project_progress(output, damage);
                        output.uncommitted_tail(scope.ordinal, &scope.chain);
                        scope.storage.findings()
                    } else {
                        (output.deliver)(EndEvent::SegmentProgress(segment.progress(damage)));
                        if let Some(finding) = segment
                            .cadence
                            .and_then(|cadence| cadence.finding(segment.ordinal))
                        {
                            (output.deliver)(EndEvent::Profile(finding));
                        }
                        projection
                            .context
                            .visibility
                            .settle(&segment.authentication);
                        output.uncommitted_tail(segment.ordinal, &segment.chain);
                        segment.storage.findings()
                    };
                    storage
                        .into_iter()
                        .flatten()
                        .filter(|finding| finding.offset < opener)
                        .for_each(|f| output.storage(f));
                }
                let mut project = |event: Event<'_>| match event {
                    Event::Sealing(notice) => (output.deliver)(EndEvent::Sealing(notice)),
                    Event::Profile(finding) => (output.deliver)(EndEvent::Profile(finding)),
                    Event::Opener(opener) => (output.deliver)(EndEvent::Opener(opener)),
                    Event::SegmentClosed(progress) => {
                        (output.deliver)(EndEvent::SegmentProgress(progress));
                    }

                    Event::Fold(frame) => (output.deliver)(EndEvent::Frame(frame)),
                    Event::FoldReplaced(frame) => (output.deliver)(EndEvent::Replaced(frame)),
                    Event::Storage { finding, .. } => output.storage(finding),
                    Event::UncommittedTail { segment, tail } => {
                        (output.deliver)(EndEvent::UncommittedTail(segment, tail));
                    }
                    Event::ItemFinding(item) => (output.deliver)(EndEvent::ItemFinding(item)),
                    Event::SegmentRecoveryRefusal(refusal) => {
                        (output.deliver)(EndEvent::SegmentRecoveryRefusal(refusal));
                    }

                    _ => {}
                };
                projection.resume(offset, damage, recovered, previous, &mut project)?;
                for (start, bytes) in [
                    (start, before),
                    (failed.start(), failed_bytes),
                    (following.start(), after),
                ] {
                    let skip = at.saturating_sub(start).min(bytes.len() as u64) as usize;
                    projection.consume(&bytes[skip..], &mut project)?;
                }
                projection.project_recovered_suffix(end, read_failure.is_some(), &mut project)?;
                let limit_before_failure = if let Some(failure) = read_failure {
                    projection.stop.replace(failure)
                } else {
                    None
                };
                let mut observation = projection.retained_observation(
                    end,
                    &mut projection.context.payload.clone(),
                    output,
                )?;
                if output.spent.is_none() {
                    output.spent = Some(projection.context.work.credit().spent()?);
                }
                // The report can describe an earlier boundary after private replay.
                // Its input position still includes the in-flight bytes.
                if !terminal {
                    observation.point.position = following.end();
                }
                // The recovered walk can hit its item limit inside the bytes
                // already received. The source failure still names its request.
                if let Some(limit) = limit_before_failure {
                    observation.point.damage_before_failure = Some(limit);
                }
                Ok(Some(EndRecovery {
                    finding: RecoveryFinding::Recovered {
                        opener,
                        damage,
                        resync,
                    },
                    projection: Some(observation),
                }))
            }
        }
    }

    /// Test disjoint candidate start ranges in the retained lookahead, in
    /// item order. The first failed item has already been scanned.
    fn scan_adjacent_opaque<'a>(
        &self,
        (failed, failed_past): (&KeptPrefix, &RecordHasher),
        following: &'a [u8],
        budget: &mut PayloadBudget,
    ) -> Result<Option<HeldRecovery<'a>>, ReadFailure> {
        let Some(segment) = self.segment.as_ref().filter(|_| self.pending.is_none()) else {
            return Ok(None);
        };
        let Some(failed_bytes) = failed.whole() else {
            return Ok(None);
        };
        let (first, _) = observed_item(failed_bytes)?;
        let Some(first) = first.filter(|&item| opaque_item(item)) else {
            return Ok(None);
        };
        let mut past = failed_past.clone();
        past.update(first.bytes());
        let mut position = segment.next_position + 1;
        let mut rest = following;
        let origin = failed.end();
        let mut scan = ResyncScan::with_origin(following, origin);
        while let (Some(item), _) = observed_item(rest)? {
            if !opaque_item(item)
                || item
                    .passes_framing_test(Some((segment.registry, segment.chain.head())), None)
                    .map_err(ReadFailure::Framing)?
            {
                break;
            }
            let before = following.len() - rest.len();
            let bytes = item.bytes();
            let candidate = match scan.scan(before..before + bytes.len(), budget) {
                Ok(None) => {
                    past.update(bytes);
                    rest = &rest[bytes.len()..];
                    position += 1;
                    continue;
                }
                Ok(Some(candidate)) => {
                    past.update(&following[before..candidate.offset]);
                    let start = origin + candidate.offset as u64;
                    let length = candidate.bytes.len();
                    Ok((
                        start + length as u64,
                        Recovered {
                            start,
                            length,
                            bytes: copy_bytes(candidate.bytes)?,
                            past,
                        },
                    ))
                }
                Err(refusal) => Err(ScanError::Capacity {
                    at: origin + refusal.offset as u64,
                    count: refusal.requested_total,
                }),
            };
            return Ok(Some(HeldRecovery {
                bytes_before: &following[..before],
                failed_offset: origin + before as u64,
                failed_bytes: bytes,
                position,
                candidate,
            }));
        }
        Ok(None)
    }
}

impl EndChain<'_> {
    pub(super) fn before_retained_nonframe(
        &mut self,
        output: &mut EndOutput<'_>,
    ) -> Result<u64, ReadFailure> {
        self.seals
            .before(self.registry, None, self.next_position, &mut |record, _| {
                (output.deliver)(EndEvent::Frame(record));
            })
    }
}

/// Retain the complete opaque items before the later loss in its segment.
fn retain_before_recovery(
    scope: &mut EndChain<'_>,
    failed: &KeptPrefix,
    held_before: &[u8],
    staged: Option<u64>,
    output: &mut EndOutput<'_>,
) -> Result<u64, ReadFailure> {
    let mut omitted = 0;
    for (mut offset, mut bytes, staged) in [
        (
            failed.start(),
            failed.whole().ok_or(ReadFailure::MissingContent)?,
            staged,
        ),
        (failed.end(), held_before, None),
    ] {
        while let (Some(item), _) = observed_item(bytes)? {
            let length = item.bytes().len();
            let extent = EndExtent {
                offset,
                length: length as u64,
                bytes: Some(item.bytes()),
                staged,
            };
            omitted += 1 + scope.before_retained_nonframe(output)?;
            omitted += scope.opaque(
                extent,
                item.names_closing_hint(),
                opaque_classification(item.classify(scope.registry))?,
                output,
            )?;
            offset += length as u64;
            bytes = &bytes[length..];
        }
    }
    Ok(omitted)
}
