// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Recovery across losses retained at a stream observation.

use super::{
    CompleteRun, EndBudgets, EndChain, EndEvent, EndExtent, EndOutput, EndRecovery, Event, Header,
    Item, ItemKind, KeptItem, KeptPrefix, MalformedReason, PayloadBudget, ReadFailure,
    RecordHasher, RecoveryFinding, ResyncReach, Resynchronization, ScanError,
    SegmentRecoveryRefusal, Stream, Tail, observed_item, opaque_classification, projection_suffix,
    recovery_damage, scan_result_run,
};
use std::sync::Arc;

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
        match scan {
            Ok((_, None)) => Ok(None),
            Err(ScanError::Capacity { at, count }) => {
                let refusal = if self.complete_loss.is_some() {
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
                let boundary = failed.start();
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
                point.left_out = self.left_out;
                point.segment_end = (self.next_ordinal != 0).then_some(boundary);
                if let Some(segment) = &self.segment {
                    let scope = segment.end_chain()?;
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
                let (offset, damaged_bytes) = (failed.start(), failed_bytes);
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
                projection.left_out = self.left_out;
                projection.context.visibility = self.context.visibility;
                let mut previous = self.previous_link();
                if let Some(segment) = &self.segment {
                    let retains_pending = self.pending.is_some()
                        && self
                            .previous
                            .as_ref()
                            .is_some_and(|previous| previous.prefix.start() < failed.start());
                    let storage = if retains_pending {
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

/// A projection keeps the actual link and budget state of the items it has
/// already retained. Only a passing item's interior can extend the next run.
struct HeldWalk<'a> {
    bytes: &'a [u8],
    origin: u64,
    offset: u64,
    past: RecordHasher,
    prior: Option<(&'a [u8], RecordHasher)>,
    position: u64,
}

impl Stream<'_> {
    pub(super) fn retain_held<'a>(
        &'a self,
        loss: &'a super::CompleteLoss,
        bytes: &'a [u8],
        (scope, next_ordinal): (&mut Option<EndChain<'a>>, &mut u64),
        observation: &mut super::Observation,
        budget: &mut EndBudgets<'_, '_, '_, '_>,
    ) -> Result<(), ReadFailure> {
        let origin = loss.held.start();
        let mut walk = HeldWalk {
            bytes,
            origin,
            offset: origin,
            past: self.item_past.clone(),
            prior: None,
            position: scope.as_ref().map_or_else(
                || self.skipped_items.map_or(1, |n| n + 1),
                |s| s.next_position,
            ),
        };
        let point = &mut observation.point;
        let terminal = point.end || matches!(self.stop, Some(Tail::ReadFailed { .. }));
        let mut boundary = loss.run.last_complete_boundary();
        let mut replay = None;
        let mut stop = self.stop;
        loop {
            let rest = walk.rest()?;
            let (item, malformed) = observed_item(rest)?;
            let next = match item {
                Some(current) => observed_item(&rest[current.bytes().len()..])?.0,
                None => None,
            };
            let witness = next
                .map(Item::frame)
                .transpose()
                .map_err(ReadFailure::Framing)?
                .flatten();
            let links = scope.as_ref().map(|s| (s.registry, s.chain.head()));
            let passes = match item {
                Some(current) => current
                    .passes_framing_test(links, witness.as_ref())
                    .map_err(ReadFailure::Framing)?,
                None => false,
            };
            let mut recovery = None;
            let mut current = item;
            if !passes
                && !rest.is_empty()
                && (item.is_some() || malformed || point.end)
                && !matches!(
                    stop,
                    Some(Tail::ItemCount { .. } | Tail::NestingDepth { .. })
                )
            {
                let failed = item.map_or(rest, Item::bytes);
                let run = replay.as_ref().unwrap_or(&loss.run);
                match walk.scan(run, failed, terminal, budget.payload) {
                    Ok((_, None)) => {}
                    Ok((_, Some(hit))) => {
                        let damage = recovery_damage(
                            failed,
                            walk.offset,
                            hit.start.saturating_sub(walk.offset),
                        )?;
                        point.left_out += u64::from(hit.start > walk.offset);
                        walk.offset = hit.start;
                        walk.past = hit.past;
                        let opener = observed_item(walk.rest()?)?
                            .0
                            .ok_or(ReadFailure::MissingContent)?;
                        let header = Header::decode_resync(opener).map_err(ReadFailure::Wire)?;
                        let resync = Resynchronization::read(
                            header,
                            hit.start,
                            ResyncReach::Scanned,
                            (&walk.past, self.origin == 0),
                            self.limits.payload.decoded_bytes_per_read,
                        )
                        .ok_or(ReadFailure::MissingContent)?;
                        let finding = RecoveryFinding::Recovered {
                            opener: hit.start,
                            damage,
                            resync,
                        };
                        observation.recovery.get_or_insert(finding);
                        recovery = Some(finding);
                        current = Some(opener);
                        // P1 counts the delimited lookahead even when the
                        // resync supersedes it. Count the opener once, then
                        // delimit the bytes after it under the remaining limit.
                        let mut suffix = CompleteRun::new(
                            hit.start + hit.length as u64,
                            run.remaining_items() - 1,
                            self.nesting_depth,
                        );
                        let after = &walk.rest()?[hit.length..];
                        let (taken, result) = suffix.advance(after);
                        let offset = hit.start + hit.length as u64 + taken as u64;
                        let refusal = match result {
                            Err(cause)
                                if matches!(cause.kind(), super::DecodeErrorKind::Depth { .. }) =>
                            {
                                point.position = cause.offset() + 1;
                                Some(Self::nesting_tail(cause, offset, self.nesting_depth)?)
                            }
                            Err(cause) => return Err(ReadFailure::Framing(cause)),
                            Ok(())
                                if taken < after.len()
                                    && suffix.remaining_items() == 0
                                    && suffix.region_start().is_none() =>
                            {
                                Some(Tail::ItemCount {
                                    offset,
                                    length: (after.len() - taken) as u64,
                                    count: self.limits.items.saturating_add(1),
                                })
                            }
                            Ok(()) => None,
                        };
                        if let Some(refusal) = refusal {
                            walk.bytes = &walk.bytes[..(offset - origin) as usize];
                            if matches!(stop, Some(Tail::ReadFailed { .. })) {
                                point.damage_before_failure = Some(refusal);
                            } else {
                                stop = Some(refusal);
                                point.tail = stop;
                            }
                        }
                        replay = Some(suffix);
                    }
                    Err(ScanError::Depth(cause)) => {
                        point.position = cause.offset() + 1;
                        point.tail =
                            Some(Self::nesting_tail(cause, walk.offset, self.nesting_depth)?);
                        point.damage_before_failure = None;
                        break;
                    }
                    Err(ScanError::Capacity { at, count }) => {
                        if let Some(segment) = next_ordinal.checked_sub(1) {
                            (budget.output.deliver)(EndEvent::SegmentRecoveryRefusal(
                                SegmentRecoveryRefusal {
                                    segment,
                                    position: walk.position - u64::from(at < walk.offset),
                                    offset: at,
                                    count,
                                },
                            ));
                        }
                        observation
                            .recovery
                            .get_or_insert(RecoveryFinding::Capacity { offset: at, count });
                    }
                    Err(ScanError::Reserve(cause)) => return Err(cause.into()),
                    Err(ScanError::Frame(cause)) => return Err(ReadFailure::Framing(cause)),
                }
            }
            let Some(current) = current else {
                if (point.end || replay.is_some()) && stop.is_none() {
                    let length = rest.len() as u64;
                    let offset = walk.offset;
                    point.tail = if length == 0 {
                        None
                    } else if malformed {
                        Some(Tail::Undelimitable { offset, length })
                    } else {
                        point.end.then_some(Tail::Torn { offset, length })
                    };
                }
                break;
            };
            let extent = EndExtent {
                offset: walk.offset,
                length: current.bytes().len() as u64,
                bytes: Some(current.bytes()),
                staged: None,
            };
            let envelope = current.frame().map_err(ReadFailure::Framing)?;
            let healed = envelope
                .as_ref()
                .zip(links)
                .is_some_and(|(frame, (registry, head))| {
                    frame.check_link(head, witness.as_ref(), registry).state
                        == super::LinkState::Healed
                });
            let ordinal = *next_ordinal;
            point.left_out += self.retain_end_item(
                (scope, next_ordinal),
                (current, envelope),
                witness.as_ref(),
                None,
                budget,
                (extent, &walk.past, recovery),
            )?;
            walk.position = if ordinal == *next_ordinal {
                walk.position + 1
            } else {
                1
            };
            walk.prior = (passes && !healed).then(|| {
                let mut past = walk.past.clone();
                past.update(&current.bytes()[..1]);
                (&current.bytes()[1..], past)
            });
            walk.offset += extent.length;
            walk.past.update(current.bytes());
            if replay.is_some() {
                boundary = walk.offset;
            }
        }
        point.segment_end =
            (*next_ordinal != 0).then(|| super::segment_end_at(point.tail, boundary));
        Ok(())
    }
}

impl<'a> HeldWalk<'a> {
    fn rest(&self) -> Result<&'a [u8], ReadFailure> {
        let at = self
            .offset
            .checked_sub(self.origin)
            .and_then(|n| usize::try_from(n).ok())
            .ok_or(ReadFailure::MissingContent)?;
        self.bytes.get(at..).ok_or(ReadFailure::MissingContent)
    }

    fn scan(
        &mut self,
        run: &CompleteRun,
        failed: &[u8],
        terminal: bool,
        budget: &mut PayloadBudget,
    ) -> Result<(u64, Option<super::Recovered>), ScanError> {
        let later = run.at_held_loss(self.offset + failed.len() as u64);
        let (prefix, past) = self
            .prior
            .take()
            .unwrap_or_else(|| (&[][..], self.past.clone()));
        let end = (self.offset - self.origin) as usize + failed.len();
        scan_result_run(
            &later,
            (
                self.offset - prefix.len() as u64,
                [prefix, failed, &self.bytes[end..]],
                past,
            ),
            self.origin + self.bytes.len() as u64,
            terminal,
            budget,
        )
    }
}
