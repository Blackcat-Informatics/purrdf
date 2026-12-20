// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Recovery across losses retained at a stream observation.

use super::{
    CompleteRun, EndBudgets, EndChain, EndEvent, EndExtent, EndOutput, EndRecovery, Event, Header,
    Item, ItemKind, KeptItem, KeptPrefix, MalformedReason, PayloadBudget, ReadFailure,
    RecordHasher, Recovered, RecoveryFinding, ResyncReach, Resynchronization, ScanError,
    SegmentRecoveryRefusal, Stream, Tail, observed_item, opaque_classification, projection_suffix,
    recovery_damage, scan_result_run,
};
use std::sync::Arc;

pub(super) struct HeldRecovery<'a> {
    bytes_before: &'a [u8],
    pub(super) failed_offset: u64,
    pub(super) failed_bytes: &'a [u8],
    pub(super) position: u64,
    pub(super) candidate: Result<(u64, Recovered), ScanError>,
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
        let held = if matches!(scan, Ok((at, None)) if at >= failed.end())
            && !self
                .complete_loss
                .as_ref()
                .is_some_and(|loss| loss.held_opaque)
        {
            self.scan_held_losses(run, (failed, failed_past), after, (end, terminal), budget)?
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
        let skipped_before = held
            .as_ref()
            .zip(self.skipped_items)
            .map_or(0, |(held, items)| held.position - items);
        let scan = held.map_or(scan, |held| {
            held.candidate.map(|(at, candidate)| (at, Some(candidate)))
        });
        match scan {
            Ok((_, None)) => Ok(None),
            Err(ScanError::Capacity { at, count }) => {
                let refusal = if let Some((_, boundary, _, position)) = held_prefix {
                    self.placed_recovery_refusal(failed.start(), at, count)
                        .map(|refusal| SegmentRecoveryRefusal {
                            position: position - u64::from(at < boundary),
                            ..refusal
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
                    finding: Some(RecoveryFinding::Capacity { offset: at, count }),
                    projection: None,
                }))
            }
            Err(ScanError::Depth(cause)) => {
                let boundary =
                    held_prefix.map_or_else(|| failed.start(), |(_, offset, _, _)| offset);
                let position = cause.offset() + 1;
                let tail = Self::nesting_tail(cause, boundary, self.nesting_depth)?;
                let mut observation = super::Observation {
                    point: self.point(false),
                    recovery: None,
                    storage: self.storage_findings(),
                };
                let point = &mut observation.point;
                point.end = end;
                point.position = position;
                point.file_end = super::FileEnd::NotRead;
                point.tail = Some(tail);
                point.damage_before_failure = None;
                point.left_out = self.left_out + skipped_before;
                point.segment_end = (self.next_ordinal != 0).then_some(boundary);
                if let Some(segment) = &self.segment {
                    let mut scope = segment.end_chain()?;
                    if let Some((before, ..)) = held_prefix {
                        point.left_out += retain_before_recovery(
                            &mut scope,
                            failed,
                            before,
                            self.span_in_flight,
                            output,
                        )?;
                    }
                    scope.project_progress(output, None);
                    observation.storage = scope.storage.findings();
                }
                Ok(Some(EndRecovery {
                    finding: None,
                    projection: Some(observation),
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
                    self.context.payload_mode,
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
                projection.left_out = self.left_out + skipped_before;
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
                            payload_mode: projection.context.payload_mode,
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
                    finding: Some(RecoveryFinding::Recovered {
                        opener,
                        damage,
                        resync,
                    }),
                    projection: Some(observation),
                }))
            }
        }
    }

    /// Retain the nonframe prefix before a later loss on the private
    /// stream. Its complete run has already counted these items.
    pub(super) fn retain_projected_prefix(
        &mut self,
        boundary: u64,
        emit: &mut impl FnMut(Event<'_>),
    ) -> Result<KeptPrefix, ReadFailure> {
        let loss = self
            .complete_loss
            .take()
            .ok_or(ReadFailure::MissingContent)?;
        let super::FailedFrame::New(failed) = loss.frame else {
            return Err(ReadFailure::MissingContent);
        };
        let held = if loss.run.needs_witness() {
            self.take_input(self.input.prefix.end()).prefix
        } else {
            loss.held
        };
        self.observed = self.limits.items - loss.run.remaining_items();
        let mut past = failed.past.clone();
        past.update(
            failed
                .item
                .prefix
                .whole()
                .ok_or(ReadFailure::MissingContent)?,
        );
        self.accept(failed.item, failed.past, failed.payload, None, emit)?;
        let mut offset = held.start();
        let mut rest = held.whole().ok_or(ReadFailure::MissingContent)?;
        while offset < boundary {
            let mut item = self.new_input(offset);
            let predecessors = || {
                self.segment
                    .as_ref()
                    .map_or(([0; super::DIGEST_LENGTH], None), |segment| {
                        segment.chain.next_predecessors()
                    })
            };
            let super::InputStep::Complete(len) =
                item.receive_with_lengths(rest, predecessors, None)?
            else {
                return Err(ReadFailure::MissingContent);
            };
            self.accept(item, past.clone(), None, None, emit)?;
            past.update(&rest[..len]);
            rest = &rest[len..];
            offset += len as u64;
        }
        Ok(held)
    }

    /// Test disjoint candidate start ranges in the retained lookahead, in
    /// item order. The first failed item has already been scanned.
    pub(super) fn scan_held_losses<'a>(
        &self,
        run: &CompleteRun,
        (failed, failed_past): (&KeptPrefix, &RecordHasher),
        following: &'a [u8],
        (end, terminal): (bool, bool),
        budget: &mut PayloadBudget,
    ) -> Result<Option<HeldRecovery<'a>>, ReadFailure> {
        if self.pending.is_some() {
            return Ok(None);
        }
        let segment = self.segment.as_ref();
        let Some(first_position) = segment.map(|s| s.next_position).or(self.skipped_items) else {
            return Ok(None);
        };
        let links = segment.map(|s| (s.registry, s.chain.head()));
        let Some(failed_bytes) = failed.whole() else {
            return Ok(None);
        };
        let (first, _) = observed_item(failed_bytes)?;
        let Some(first) = first.filter(|&item| retained_nonframe(item)) else {
            return Ok(None);
        };
        let mut past = failed_past.clone();
        past.update(first.bytes());
        let mut position = first_position + 1;
        let mut rest = following;
        let origin = failed.end();
        let mut preceding = None;
        while !rest.is_empty() {
            let (item, malformed) = observed_item(rest)?;
            let bytes = if let Some(item) = item {
                if !retained_nonframe(item) {
                    break;
                }
                if item
                    .passes_framing_test(links, None)
                    .map_err(ReadFailure::Framing)?
                {
                    // This item has no scan of its own. If its successor
                    // fails, include the item except for its first byte.
                    let mut prior = past.clone();
                    prior.update(&item.bytes()[..1]);
                    preceding = Some((&item.bytes()[1..], prior));
                    past.update(item.bytes());
                    rest = &rest[item.bytes().len()..];
                    position += 1;
                    continue;
                }
                item.bytes()
            } else if malformed || end {
                rest
            } else {
                break;
            };
            let before = following.len() - rest.len();
            let start = origin + before as u64;
            let later = run.at_held_loss(start + bytes.len() as u64);
            let (prefix, prior) = preceding.take().unwrap_or_else(|| (&[][..], past.clone()));
            let candidate = match scan_result_run(
                &later,
                (
                    start - prefix.len() as u64,
                    [prefix, bytes, &rest[bytes.len()..]],
                    prior,
                ),
                origin + following.len() as u64,
                terminal,
                budget,
            ) {
                Ok((_, None)) => {
                    past.update(bytes);
                    rest = &rest[bytes.len()..];
                    position += 1;
                    continue;
                }
                Ok((at, Some(recovered))) => Ok((at, recovered)),
                Err(cause) => Err(cause),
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

// Opaque and closing items leave the segment, predecessor and decoded
// budget in place. An opener or frame needs its own link and payload walk.
fn retained_nonframe(item: Item<'_>) -> bool {
    !matches!(
        item.classify(core::num::NonZeroU64::MAX),
        Ok(ItemKind::Header | ItemKind::Resync | ItemKind::Frame)
    )
}

impl EndChain<'_> {
    pub(super) fn retain_nonframe(
        &mut self,
        item: Item<'_>,
        extent: EndExtent<'_>,
        classification: Result<ItemKind, MalformedReason>,
        output: &mut EndOutput<'_>,
    ) -> Result<u64, ReadFailure> {
        if let Ok(kind @ (ItemKind::Offsets | ItemKind::Locator | ItemKind::SnapshotLocator)) =
            classification
        {
            let omitted = self.judge_item(output);
            self.storage
                .item(extent.offset, item, kind, &mut |f| output.storage(f))?;
            self.next_position += 1;
            return Ok(omitted);
        }
        Ok(1 + self.opaque(
            extent,
            item.names_closing_hint(),
            opaque_classification(classification)?,
            output,
        )?)
    }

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

/// Retain the complete nonframe items before the later loss in its segment.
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
            omitted += scope.before_retained_nonframe(output)?;
            omitted +=
                scope.retain_nonframe(item, extent, item.classify(scope.registry), output)?;
            offset += length as u64;
            bytes = &bytes[length..];
        }
    }
    Ok(omitted)
}
