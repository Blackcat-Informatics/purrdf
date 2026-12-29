// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Recovery across losses retained at a stream observation.

use super::{
    CompleteRun, EndBudgets, EndChain, EndEvent, EndExtent, EndOutput, EndRecovery, Event,
    FrameEnvelope, Header, Item, ItemKind, KeptItem, KeptPrefix, LinkCheck, LinkState,
    MalformedReason, PayloadBudget, PendingPayload, ReadFailure, RecordHasher, RecoveryFinding,
    ResyncReach, Resynchronization, ScanError, SegmentRecoveryRefusal, Stream, Tail, observed_item,
    opaque_classification, projection_suffix, recovery_damage, scan_result_run,
};
use crate::v2::stored_reference::WithHeld;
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
            self.recovery_window(),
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
                let boundary = super::recovery_boundary(cause.offset(), failed.start(), start);
                let tail = Self::nesting_tail(cause, boundary, self.nesting_depth)?;
                let mut observation = super::Observation {
                    point: self.point(false),
                    recovery: None,
                    storage: self.storage_findings(),
                };
                let point = &mut observation.point;
                point.end = end;
                point.file_end = super::FileEnd::NotRead;
                point.refuse_limit(tail);
                point.left_out = self.left_out;
                point.segment_end = (self.next_ordinal != 0).then_some(boundary);
                output.declared = false;
                let mut credit = self.context.work.projection();
                let observation = self.retain_pending_prefix(
                    observation,
                    (budget, &mut credit),
                    output,
                    None,
                    self.context.work.openings_only,
                )?;
                output.spent = Some(credit.spent()?);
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
                let replay = |output: &mut EndOutput<'_>,
                              recovered: super::Recovered,
                              work: super::ForwardWork<'_>| {
                    let mut projection = Stream::with_shared_signatures(
                        self.limits,
                        Arc::clone(&self.context.signatures),
                        self.context.sealing,
                        self.context.payload_mode,
                        work,
                    )
                    .with_nesting_depth(self.nesting_depth);
                    // All these bytes are part of the same source observation.
                    // Borrow the live index, including its partial candidates.
                    projection.projected_window = Some(self.recovery_window());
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
                                openings_only: projection.context.work.openings_only,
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
                    projection.project_recovered_suffix(
                        end,
                        read_failure.is_some(),
                        &mut project,
                    )?;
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
                    if output.work_from.is_none() {
                        output.work_from = Some(projection.previous.as_ref().map_or_else(
                            || projection.input.prefix.start(),
                            |item| item.prefix.start(),
                        ));
                    }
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
                };
                // A scan can expose several complete frames together, even
                // inside a single lost item. Debit R11 for the entire recovered
                // suffix before the first verification at that source boundary.
                let mut work = self.context.work.clone();
                if !work.openings_only
                    && self.context.sealing.offers_keys()
                    && !self.context.signatures.held_keys().is_empty()
                {
                    let mut openings = work.clone();
                    openings.openings_only = true;
                    let mut discard = |_| {};
                    let mut scratch = EndOutput::at_point(end, &mut discard);
                    scratch.declared = output.declared;
                    let copy = super::Recovered {
                        start: recovered.start,
                        length: recovered.length,
                        bytes: crate::v2::fields::copy_bytes(&recovered.bytes)?,
                        past: recovered.past.clone(),
                    };
                    replay(&mut scratch, copy, openings)?;
                    work.resume(scratch.spent.ok_or(ReadFailure::MissingContent)?)?;
                }
                replay(output, recovered, work)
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
    window: &'a super::HeldWindow,
}

/// A pending link can lose its witness or contain the byte refused by
/// the next recovery. Its payload has already consumed decoded credit.
struct HeldFrame<'a> {
    frame: FrameEnvelope<'a>,
    link: LinkCheck,
    extent: EndExtent<'a>,
    payload: PendingPayload,
    malformed: bool,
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
            window: self.recovery_window(),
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
        let mut held: Option<HeldFrame<'_>> = None;
        loop {
            let rest = walk.rest()?;
            let (item, malformed) = observed_item(rest)?;
            let healing = held
                .as_ref()
                .is_some_and(|f| f.link.state == LinkState::Healed);
            let next = match item {
                Some(current) if !healing => observed_item(&rest[current.bytes().len()..])?.0,
                _ => None,
            };
            let witness = next
                .map(Item::frame)
                .transpose()
                .map_err(ReadFailure::Framing)?
                .flatten();
            let envelope = item
                .map(Item::frame)
                .transpose()
                .map_err(ReadFailure::Framing)?
                .flatten();
            let mut prepared = None;
            let mut provisional = None;
            let passes = if let (Some(frame), Some(chain)) = (envelope, scope.as_ref()) {
                budget
                    .payload_mode
                    .admit_frame(&frame, chain.registry, walk.offset)?;
                let head = held
                    .as_ref()
                    .and_then(|held| held.link.effective_identifier.as_ref())
                    .unwrap_or_else(|| chain.chain.head());
                let wire = frame.check_wire(head, witness.as_ref(), chain.registry);
                let framed = wire.passes_framing();
                if framed
                    && (wire.link.state == LinkState::Healed
                        || (frame.bytes().len() > crate::v2::NESTING_LIMIT
                            && frame.bytes().len() < rest.len()))
                {
                    provisional = Some((wire.link, wire.malformed.is_some()));
                }
                // P1 §6.7 step 4 charges the failing frame before the
                // candidate, even if recovery discards that frame.
                if !framed {
                    let prior = held
                        .as_ref()
                        .filter(|f| f.link.effective_identifier.is_some());
                    let ordinal = chain.chain.next_ordinary() + u64::from(prior.is_some());
                    let targets = WithHeld {
                        earlier: chain
                            .direct
                            .layered(chain.base_direct, ordinal)
                            .with_spool(budget.payload_mode.spool()),
                        held: prior
                            .map(|f| f.payload.target(&f.frame, f.link.state, f.malformed))
                            .transpose()?,
                    };
                    let payload = budget.payload_mode.checked(frame.check_payload_with(
                        wire.payload.before_prefix(),
                        budget.payload,
                        &targets,
                    ))?;
                    prepared = Some(PendingPayload::deferred(payload));
                }
                framed
            } else if let Some(current) = item {
                let links = scope.as_ref().map(|s| (s.registry, s.chain.head()));
                current
                    .passes_framing_test(links, witness.as_ref())
                    .map_err(ReadFailure::Framing)?
            } else {
                false
            };
            let mut recovery = None;
            let mut refused = false;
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
                let scan_start = walk.offset
                    - walk
                        .prior
                        .as_ref()
                        .map_or(0, |(prefix, _)| prefix.len() as u64);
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
                        // The opener accounts for damage before it. Only
                        // a refusal or damage after it can precede a later
                        // failed source request.
                        point.damage_before_failure = None;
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
                            point.refuse_limit(refusal);
                            // A later failed request owns the public tail.
                            // The limit still ends this walk and all scans.
                            stop = Some(refusal);
                        }
                        replay = Some(suffix);
                    }
                    Err(ScanError::Depth(cause)) => {
                        boundary =
                            super::recovery_boundary(cause.offset(), walk.offset, scan_start);
                        point.refuse_limit(Self::nesting_tail(
                            cause,
                            boundary,
                            self.nesting_depth,
                        )?);
                        refused = true;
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
            if let (Some(held), Some(chain)) = (held.take(), scope.as_mut())
                && (!refused || held.extent.offset < boundary)
            {
                let link = if healing && (recovery.is_some() || refused) {
                    held.frame
                        .check_link(chain.chain.head(), None, chain.registry)
                } else {
                    held.link
                };
                point.left_out += chain.retain(
                    held.frame,
                    link,
                    Some(&held.payload),
                    budget,
                    &self.context.signatures,
                    held.extent,
                )?;
            }
            if refused {
                break;
            }
            let Some(current) = current else {
                if replay.is_some()
                    && matches!(stop, Some(Tail::ReadFailed { .. }))
                    && malformed
                    && point.damage_before_failure.is_none()
                {
                    point.damage_before_failure = Some(Tail::Undelimitable {
                        offset: walk.offset,
                        length: rest.len() as u64,
                    });
                }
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
            let ordinal = *next_ordinal;
            if let (Some((link, malformed)), Some(frame)) = (provisional, envelope) {
                // A passing witness waits for the preceding frame's
                // decoded inner length and dictionary reservations.
                let chain = scope.as_ref().ok_or(ReadFailure::MissingContent)?;
                let ordinary = chain.chain.next_ordinary();
                chain
                    .content
                    .position_payload(budget.payload, &chain.summaries, ordinary);
                let targets = chain
                    .direct
                    .layered(chain.base_direct, ordinary)
                    .with_spool(budget.payload_mode.spool());
                let payload = budget.payload_mode.checked(frame.check_payload_with(
                    frame.payload_wire(chain.registry),
                    budget.payload,
                    &targets,
                ))?;
                held = Some(HeldFrame {
                    malformed,
                    frame,
                    link,
                    extent,
                    payload: PendingPayload::save(payload),
                });
            } else {
                point.left_out += self.retain_end_item(
                    (scope, next_ordinal),
                    (current, if recovery.is_some() { None } else { envelope }),
                    witness.as_ref(),
                    prepared.as_ref(),
                    budget,
                    (extent, &walk.past, recovery),
                )?;
            }
            walk.position = if ordinal == *next_ordinal {
                walk.position + 1
            } else {
                1
            };
            walk.prior = (passes
                && held
                    .as_ref()
                    .is_none_or(|f| f.link.state != LinkState::Healed))
            .then(|| {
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
        // Only the preceding passing item and the unfinished suffix
        // can expose further frames when the next input arrives.
        budget.output.work_from = Some(
            walk.prior
                .map_or(walk.offset, |(prior, _)| walk.offset - prior.len() as u64),
        );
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
            self.window,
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
