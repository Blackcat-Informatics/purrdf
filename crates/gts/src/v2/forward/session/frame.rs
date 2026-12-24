// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Deciding and delivering a frame: every check and debit of a frame is made
//! before the first event of it, and of a frame settled at the same item
//! boundary, is delivered.

#[allow(
    clippy::wildcard_imports,
    reason = "this module is the second half of its parent and names the same items"
)]
use super::*;
use crate::v2::REGISTRY_VERSION;
use crate::v2::certification::admission;
use crate::v2::sealing::PendingKey;
use sealing::KeyRecord;

/// A key declaration the frame prepared.
pub(super) enum Prepared {
    /// The key waits for the layout the next envelope decides.
    Key(PendingKey<'static>),
    /// The layout is decided with the envelope that follows the frame.
    Settled(bool),
}

/// A frame whose checks and work-budget debits are made and whose events are
/// not yet delivered. The state of the frame that an earlier frame's fold can
/// change waits for [`Segment::deliver`]: its layout notice, its place among
/// the members, its visibility and its signature counts.
pub(super) struct Decided<'e, 'p> {
    envelope: FrameEnvelope<'e>,
    link: LinkCheck,
    position: u64,
    prefix: &'p KeptPrefix,
    span_start: Option<u64>,
    checked: crate::v2::FrameCheck<'e>,
    class: crate::v2::link::FrameClass,
    stopped: bool,
    /// The head and range an index frame's claims are compared with.
    index_basis: Option<(Digest, crate::v2::Range)>,
    parity_check: Option<ParityCheck<'e>>,
    fold: FrameFold,
    ordinary: u64,
    payload_origin: u64,
    unsealed: Option<Result<sealing::Unsealed, ReadFailure>>,
    prepared_key: Option<Result<Prepared, ReadFailure>>,
    /// The payload budget as it stood before the decoded length of the inner
    /// frame was charged to the read: the fold decodes against it, so that
    /// the length is charged once.
    inner_budget: Option<PayloadBudget>,
    commit: Option<CommitCheck>,
    signature_checks: Vec<SignatureCheck>,
    counted: Option<crate::v2::signature::Counted>,
    /// The key notices the frame's decision queued.
    notices: Vec<crate::v2::forward::SealNotice>,
}

impl Decided<'_, '_> {
    /// A held frame's fold stopped content after this frame was decided: the
    /// frame reports the stop and is not folded, as when decided after it.
    /// Only a frame with no opening is decided before that fold, so no debit
    /// of this frame depends on the stop.
    fn restop(&mut self) {
        self.stopped = true;
        if let Some(ParityCheck::UnknownGeometry { report, .. }) = &mut self.parity_check {
            *report = false;
        }
        let plain_parity = self.checked.kind == Some(FrameType::Parity)
            && !matches!(self.parity_check, Some(ParityCheck::UnknownGeometry { .. }));
        let fold = stopped_fold(self.fold, plain_parity);
        if fold != self.fold {
            self.fold = fold;
            self.prepared_key = None;
            self.unsealed = None;
        }
    }

    /// Take the key a keys frame prepared, leaving a refusal in place.
    fn take_key(&mut self) -> Option<PendingKey<'static>> {
        match self.prepared_key.take() {
            Some(Ok(Prepared::Key(key))) => Some(key),
            other => {
                self.prepared_key = other;
                None
            }
        }
    }
}

/// The fold of a frame decided while content ran, as it is once a held
/// frame's fold stopped content: the verdict
/// [`FrameFold::wire_checks`] gives with `stopped` set. A malformed frame or a
/// broken link, and a parity frame that is not content, keep their verdict;
/// every other verdict yields to the stop.
pub(super) const fn stopped_fold(fold: FrameFold, plain_parity: bool) -> FrameFold {
    match fold {
        _ if plain_parity => fold,
        FrameFold::Opaque(OpaqueReason::Malformed | OpaqueReason::ChainBreak) => fold,
        _ => FrameFold::Opaque(OpaqueReason::Stopped),
    }
}

/// What the item boundary of a frame settled before it.
pub(super) enum Lookahead<'e, 'p> {
    /// Nothing is settled yet.
    Unchanged,
    /// The held frame is settled and the new frame is held again.
    Settled,
    /// The held frame is settled and delivered, and the new frame is
    /// decided with its debits made.
    Decided(Box<Decided<'e, 'p>>),
}

/// Deliver the result of a keys frame whose layout is decided.
pub(super) fn emit_key_record(record: KeyRecord, emit: &mut impl FnMut(Event<'_>)) -> u64 {
    if let Some(id) = record.identifier {
        emit(Event::Identifier(
            Arrival {
                segment: record.result.segment,
                position: record.result.position,
                kind: ArrivalKind::Frame,
                index: 0,
                status: ArrivalStatus::Folded,
                finality: ArrivalFinality::Settled,
            },
            id,
        ));
    }
    emit(Event::Fold(record.result));
    record.omitted
}

impl Stream<'_> {
    /// Decide the frame that settles a held frame, and the layout of a keys
    /// frame that waits for it, at one item boundary, when the new frame has
    /// key resolutions, an opening or signature records to debit. Every debit
    /// of the boundary is made before an event of it is delivered, in the
    /// order of a read: the openings of the held frame and the new frame
    /// first, then the signature checks of the held frame and the new frame,
    /// and only then the events of the held frame. A sealed frame opens only
    /// while content runs, and in a segment of a registry newer than the
    /// second the fold of a held frame can stop content, so there the
    /// boundary first runs the held frame's fold on scratch state, without
    /// events, to learn whether it stops content, and decides a sealed frame
    /// that heals it with that result.
    pub(super) fn settle_boundary<'e, 'p>(
        &mut self,
        links: &AdjacentLinks,
        envelope: Option<&FrameEnvelope<'e>>,
        capture: Option<&FrameCapture>,
        (prefix, prepared): (&'p KeptPrefix, &mut Option<PendingPayload>),
        emit: &mut impl FnMut(Event<'_>),
    ) -> Result<Lookahead<'e, 'p>, ReadFailure> {
        let Some(envelope) = envelope.copied() else {
            return Ok(Lookahead::Unchanged);
        };
        let sealed = envelope.read_field(FrameField::FrameType).uint().ok()
            == Some(FrameType::Sealed as u64);
        let debits = sealed
            || envelope
                .read_field(FrameField::Signatures)
                .array()
                .is_ok_and(|count| count != 0);
        let waiting = self
            .segment
            .as_ref()
            .is_some_and(|segment| segment.seals.waits());
        if !debits
            || self.skipped_items.is_some()
            || self.segment.is_none()
            || (self.pending.is_none() && !waiting)
        {
            return Ok(Lookahead::Unchanged);
        }
        let segment = self.segment.as_mut().ok_or(ReadFailure::MissingContent)?;
        let (held_capture, held_meta) = match self.pending.take() {
            Some(PendingFrame {
                capture,
                position,
                payload,
                span_start,
                ..
            }) => (Some(capture), Some((position, payload, span_start))),
            None => (None, None),
        };
        let mut previous = if held_capture.is_some() {
            Some(self.previous.take().ok_or(ReadFailure::MissingContent)?)
        } else {
            None
        };
        let mut held_frame =
            if let (Some(capture), Some((position, payload, span_start)), Some(previous)) =
                (&held_capture, held_meta, &previous)
            {
                let link = segment
                    .chain
                    .settle(links.pending)
                    .ok_or(ReadFailure::MissingContent)?;
                let frame = capture.envelope().ok_or(ReadFailure::MissingContent)?;
                let decided = segment.open(
                    frame,
                    link,
                    ItemLocation {
                        position,
                        prefix: &previous.prefix,
                        span_start,
                    },
                    FramePayload::Checked(payload),
                    &mut self.context,
                    false,
                )?;
                let mut decided = decided;
                segment.charge_inner(&mut decided, &mut self.context);
                Some((decided, link))
            } else {
                None
            };
        let position = held_frame
            .as_ref()
            .map_or(segment.next_position, |(decided, _)| decided.position + 1);
        // The layout of a keys frame is decided with this envelope before the
        // envelope opens: the key joins the table first.
        let mut record = None;
        if !envelope.transparent() {
            if let Some((decided, _)) = &mut held_frame
                && let Some(key) = decided.take_key()
            {
                let holds =
                    segment
                        .seals
                        .settle_prepared(key, segment.registry, &envelope, position)?;
                decided.prepared_key = Some(Ok(Prepared::Settled(holds)));
            } else {
                record = segment
                    .seals
                    .settle_state(segment.registry, Some(&envelope), position)?;
            }
        }
        let key_notices = segment.seals.drain_findings(segment.ordinal)?;
        let provisional = links
            .current
            .unwrap_or_else(|| segment.chain.inspect(&envelope));
        let held_again = self.observed < self.limits.items && Chain::can_hold(provisional);
        let predicted = match &held_frame {
            Some((decided, _)) if sealed && !held_again => {
                Some(segment.fold_stops_content(decided, &self.context)?)
            }
            _ => None,
        };
        // The held frame can reserve terms or a summary interval. Charge
        // the witness signatures here, then check its payload after delivery.
        let waits_for_prefix = held_frame.is_some()
            && segment.registry.get() > REGISTRY_VERSION
            && matches!(
                envelope
                    .read_field(FrameField::FrameType)
                    .uint()
                    .ok()
                    .and_then(|n| FrameType::from_registry(n, segment.registry)),
                Some(FrameType::Terms | FrameType::Summary)
            );
        let mut next_decided = if held_again || waits_for_prefix {
            None
        } else {
            let stored = capture.and_then(|capture| capture.stored_check(segment.registry));
            Some(
                segment.open(
                    envelope,
                    provisional,
                    ItemLocation {
                        position,
                        prefix,
                        span_start: self.span_in_flight,
                    },
                    prepared
                        .take()
                        .map_or(FramePayload::Stored(stored), FramePayload::Checked),
                    &mut self.context,
                    predicted == Some(true),
                )?,
            )
        };
        if let Some((decided, _)) = &mut held_frame {
            segment.sign(decided, &mut self.context)?;
        }
        if let Some(decided) = &mut next_decided {
            segment.sign(decided, &mut self.context)?;
        } else {
            // The frame the boundary holds has its signature records charged
            // before an item of the boundary is delivered.
            self.context.work.charge_pending(
                &self.context.signatures,
                &envelope,
                provisional,
                (prefix.start(), segment.registry, &segment.opener),
                &self.context.payload,
            )?;
        }
        if let Some((decided, link)) = held_frame {
            let (omitted, folded_stop) = segment.deliver(decided, &mut self.context, emit)?;
            self.left_out += omitted;
            match predicted {
                // The scratch fold ran the decoders the fold runs: a
                // difference is a broken invariant, not a content finding.
                Some(foreseen) if foreseen != folded_stop => {
                    return Err(ReadFailure::MissingContent);
                }
                Some(_) => {}
                None if folded_stop => {
                    if let Some(decided) = &mut next_decided {
                        decided.restop();
                    }
                }
                None => {}
            }
            if let Some(previous) = &mut previous {
                previous.healed = link.state == LinkState::Healed;
            }
        }
        if previous.is_some() {
            self.previous = previous;
        }
        let record = match record {
            Some(record) => Some(record),
            None if !envelope.transparent() => {
                segment
                    .seals
                    .settle_state(segment.registry, Some(&envelope), position)?
            }
            None => None,
        };
        if let Some(record) = record {
            self.left_out += emit_key_record(record, emit);
        }
        for notice in key_notices {
            emit(Event::Sealing(notice));
        }
        Ok(next_decided.map_or(Lookahead::Settled, |decided| {
            Lookahead::Decided(Box::new(decided))
        }))
    }
}

impl Segment {
    /// Compare an admitted summary with the rows it covers.
    fn compare_summary(
        &mut self,
        content: crate::v2::fields::Fields<'_>,
        payload: &[u8],
        position: u64,
        capture_selection: bool,
    ) -> Result<Option<crate::v2::summary::ComparedSummary>, ReadFailure> {
        let (dictionary, fold) = self.content.comparison_context();
        crate::v2::summary::compare_summary_frame(
            &mut self.summary_store,
            content,
            payload,
            position,
            (
                dictionary,
                fold,
                self.content.comparison_prefix(),
                self.content.comparison_references(),
                self.registry,
            ),
            capture_selection,
            &self.direct.before(position),
        )
        .map_err(ReadFailure::from)
    }

    /// Charge the decoded length of a held sealed frame's inner frame to the
    /// read's payload budget before the payload of the frame decided with it
    /// at one item boundary, as the whole read charges them. The fold decodes
    /// against the budget as it stood before this charge, so the length is
    /// charged once.
    fn charge_inner(&self, decided: &mut Decided<'_, '_>, context: &mut Context<'_>) {
        if let Some(Ok(unsealed)) = &decided.unsealed {
            let before = context.payload.clone();
            // A refusal of the decode is the fold's to report: the budget
            // keeps it.
            let _ = crate::v2::sealing::OpenedInner::decode(
                unsealed.plain(),
                self.registry,
                &mut context.payload,
                |_| {},
            );
            decided.inner_budget = Some(before);
        }
    }

    /// Whether the fold of a decided frame stops content, found by running
    /// the fold's decoders on scratch copies of the state it reads: a view of
    /// the dictionary and the declarations, copies of the sealing state and
    /// the budgets. No event is delivered and no state of the stream changes.
    ///
    /// # Errors
    /// The failures the fold would end the read with, and allocation refusals
    /// of the copies.
    fn fold_stops_content(
        &self,
        decided: &Decided<'_, '_>,
        context: &Context<'_>,
    ) -> Result<bool, ReadFailure> {
        if self.registry.get() <= REGISTRY_VERSION || decided.fold != FrameFold::Folded {
            return Ok(false);
        }
        let (Some(kind), PayloadState::Verified(bytes)) =
            (decided.checked.kind, &decided.checked.payload.state)
        else {
            return Ok(false);
        };
        if decided.checked.malformed.is_some() || decided.link.state == LinkState::Broken {
            return Ok(false);
        }
        let mut content = self.content.suffix();
        let mut values = context.values.suffix();
        let mut formed = context.formed.clone();
        let mut check = |input: Input<'_>| {
            let checks =
                content.check(input, ContentOptions::default(), &mut values, &mut formed)?;
            let units = checks.unit_count;
            Ok((checks, units))
        };
        let result = match kind {
            FrameType::Keys => return Ok(false),
            FrameType::Sealed => {
                let Some(Ok(unsealed)) = &decided.unsealed else {
                    return Ok(false);
                };
                let mut seals = self.seals.snapshot()?;
                let mut failures = context.failures.try_clone()?;
                let mut budget = decided
                    .inner_budget
                    .clone()
                    .unwrap_or_else(|| context.payload.clone());
                seals
                    .inspect(
                        unsealed.duplicate()?,
                        &mut sealing::Scope {
                            inputs: context.sealing,
                            failures: &mut failures,
                            budget: &mut budget,
                            registry: self.registry,
                            opener: &self.opener,
                            ordinal: decided.ordinary,
                        },
                        check,
                    )
                    .map(|_| ())
            }
            _ => check(Input {
                kind,
                content: decided.envelope.read_field(FrameField::Content),
                bytes: bytes.as_ref(),
            })
            .map(|_| ()),
        };
        match result {
            Ok(()) => Ok(false),
            Err(error) if kind == FrameType::Sealed => {
                let mut findings = FrameFindings::default();
                let mut verdict = PayloadVerdict::read(&decided.checked.payload.state);
                let fold = sealing::refusal(error, &mut findings, &mut verdict)?;
                Ok(fold == FrameFold::Opaque(OpaqueReason::UnsupportedCritical))
            }
            Err(error) => Ok(
                ContentFinding::read(error, kind)?.reason() == OpaqueReason::UnsupportedCritical
            ),
        }
    }

    pub(super) fn frame(
        &mut self,
        envelope: FrameEnvelope<'_>,
        link: LinkCheck,
        location: ItemLocation<'_>,
        evidence: FramePayload,
        context: &mut Context<'_>,
        emit: &mut impl FnMut(Event<'_>),
    ) -> Result<u64, ReadFailure> {
        let mut decided = self.open(envelope, link, location, evidence, context, false)?;
        self.sign(&mut decided, context)?;
        self.deliver(decided, context, emit)
            .map(|(omitted, _)| omitted)
    }

    /// Open a frame: its checks, its key resolution and its opening, with the
    /// debits of stages 1 and 2, and no event. A failed debit ends the stream
    /// before any event of the frame, and of a frame opened with it at the
    /// same item boundary, is delivered. The signature checks follow in
    /// [`Self::sign`].
    fn open<'e, 'p>(
        &mut self,
        envelope: FrameEnvelope<'e>,
        link: LinkCheck,
        location: ItemLocation<'p>,
        evidence: FramePayload,
        context: &mut Context<'_>,
        stop_ahead: bool,
    ) -> Result<Decided<'e, 'p>, ReadFailure> {
        let ItemLocation {
            position,
            prefix,
            span_start,
        } = location;
        let wire = envelope.check_wire_with_link(link, self.registry);
        let reference = wire.payload.reference_position();
        self.content.position_payload(
            &mut context.payload,
            &self.summaries,
            self.chain.next_ordinary(),
        );
        let payload = match evidence {
            FramePayload::Checked(prepared) => prepared
                .settled_refusal(&envelope, wire.payload, &context.payload)?
                .unwrap_or(prepared)
                .restore(&envelope)?,
            FramePayload::Stored(stored) => context.payload_mode.checked(
                envelope.check_decoded_payload(
                    wire.payload,
                    stored,
                    &mut context.payload,
                    &self
                        .direct
                        .before(self.chain.next_ordinary())
                        .with_spool(context.payload_mode.spool()),
                ),
            )?,
        };
        let checked = envelope.finish_prepared(&wire, payload, &context.payload);
        let kind = checked.kind;
        let stopped = self.content_stopped || stop_ahead;
        let inner = match &checked.payload.state {
            PayloadState::Verified(bytes)
                if checked.malformed.is_none() && link.state != LinkState::Broken =>
            {
                Some(bytes.as_ref())
            }
            _ => None,
        };
        // The index claims are compared with the chain as it stands before
        // this frame joins it.
        let index_basis = (kind.is_some_and(FrameType::is_closing_index) && inner.is_some())
            .then(|| (*self.chain.head(), self.chain.range().clone()));
        let parity_check = if kind == Some(FrameType::Parity) {
            let check = self.parity.inspect(
                &envelope,
                &checked,
                self.chain.head(),
                self.registry,
                stopped,
            )?;
            Some(self.parity.record(check))
        } else {
            None
        };
        let parity_unknown = matches!(parity_check, Some(ParityCheck::UnknownGeometry { .. }));
        let fold = FrameFold::checked(
            &wire,
            checked.malformed.is_some(),
            ParityPayload::from(&checked.payload.state),
            stopped,
            &envelope,
            parity_unknown,
        );
        let ordinary = self.chain.range().count().get() - 1;
        self.seals.observe_envelope(&envelope, self.registry)?;
        // The P8 operations of the frame precede its signature checks. An
        // index or forbidden-layout finding never applies to a sealed frame,
        // so this fold decides its opening.
        context.work.credit().locate(prefix.start());
        let unsealed = match (kind, inner) {
            (Some(FrameType::Sealed), Some(bytes)) if fold == FrameFold::Folded => {
                let opened = self.seals.unseal(
                    &envelope,
                    bytes,
                    &mut sealing::Scope {
                        inputs: context.sealing,
                        failures: &mut context.failures,
                        budget: &mut context.payload,
                        registry: self.registry,
                        opener: &self.opener,
                        ordinal: ordinary,
                    },
                    context.work.credit(),
                );
                if let Err(ReadFailure::Stopped(stop)) = opened {
                    return Err(ReadFailure::Stopped(stop));
                }
                Some(opened)
            }
            _ => None,
        };
        let prepared_key = if fold == FrameFold::Folded && kind == Some(FrameType::Keys) {
            inner.map(|bytes| {
                self.seals
                    .prepare(position, self.registry, &envelope, bytes, context.sealing)
                    .map(Prepared::Key)
            })
        } else {
            None
        };
        if link.effective_identifier.is_some() {
            self.direct
                .record_owned(
                    ordinary,
                    &Observed {
                        envelope: &envelope,
                        malformed: checked.malformed.is_some(),
                        link: link.state,
                        payload: ObservedPayload::of(&checked.payload.state),
                    },
                    context.payload_mode.spool(),
                )
                .map_err(|error| {
                    ReadFailure::Segment(crate::v2::SegmentCheckError::Payload(error))
                })?;
        }
        let class = link.frame_class(envelope.transparent(), checked.frame_type, self.registry);
        let commit = self
            .chain
            .retain(link, checked.commit_claim, position, class)
            .map_err(|error| ReadFailure::Segment(crate::v2::SegmentCheckError::Range(error)))?;
        self.content_stopped |= matches!(checked.unknown_type, Some(UnknownFrameType::Critical(_)));
        let notices = self.seals.drain_findings(self.ordinal)?;
        Ok(Decided {
            envelope,
            link,
            position,
            prefix,
            span_start,
            checked,
            class,
            stopped,
            index_basis,
            parity_check,
            fold,
            ordinary,
            payload_origin: reference.unwrap_or(ordinary),
            unsealed,
            prepared_key,
            inner_budget: None,
            commit,
            signature_checks: Vec::new(),
            counted: None,
            notices,
        })
    }

    /// Check the signature records of an opened frame, with the debits of
    /// stage 5 in the order of the records.
    fn sign(
        &mut self,
        decided: &mut Decided<'_, '_>,
        context: &mut Context<'_>,
    ) -> Result<(), ReadFailure> {
        if context.work.openings_only {
            return Ok(());
        }
        let Some(id) = decided.link.effective_identifier else {
            return Ok(());
        };
        let kind = decided.checked.kind;
        let scope = SignatureScope {
            registry: self.registry,
            header: &self.opener,
            identifier: &id,
            ordinary: decided.ordinary,
            run_start: self.authentication.run_start,
            link_holds: decided.link.state != LinkState::Broken,
            eligible: kind != Some(FrameType::Commit)
                || decided.commit.is_some_and(|commit| commit.valid),
        };
        let fields = (decided.checked.signatures_valid
            && context
                .payload
                .admits_content(decided.envelope.field_length(FrameField::Signatures)))
        .then(|| decided.envelope.read_field(FrameField::Signatures));
        let credit = context.work.credit();
        credit.locate(decided.prefix.start());
        let (checks, counted) =
            self.authentication
                .check_frame(&context.signatures, fields, scope, kind, credit)?;
        decided.signature_checks = checks;
        decided.counted = Some(counted);
        Ok(())
    }

    /// Deliver the events of a decided frame and fold its content. The state
    /// the frame shares with its neighbours changes here, in the order of the
    /// frames: its layout, its place among the members, its visibility and its
    /// signature counts.
    pub(super) fn deliver(
        &mut self,
        decided: Decided<'_, '_>,
        context: &mut Context<'_>,
        emit: &mut impl FnMut(Event<'_>),
    ) -> Result<(u64, bool), ReadFailure> {
        let Decided {
            envelope,
            link,
            position,
            prefix,
            span_start,
            checked,
            class,
            stopped,
            index_basis,
            parity_check,
            mut fold,
            ordinary,
            payload_origin,
            unsealed,
            prepared_key,
            inner_budget,
            commit,
            signature_checks,
            counted,
            notices,
        } = decided;
        if unsealed.is_some() && inner_budget.is_none() {
            self.content
                .position_payload(&mut context.payload, &self.summaries, ordinary);
        }
        let judged = self.judge_placement(admission::closing_commit(&envelope), emit);
        let authenticates = counted.is_some_and(|counted| counted.trusted());
        let mut folded_stop = false;
        context
            .visibility
            .observe(checked.frame_type, Some(self.registry));
        let kind = checked.kind;
        let mut layout_notice = None;
        let newly_omitted = self
            .seals
            .layout(self.registry, self.ordinal, kind, |notice| {
                layout_notice = Some(notice);
            });
        let forbidden = self.seals.forbids(kind);
        self.seals.place_envelope(
            &envelope,
            self.registry,
            link.effective_identifier.map(|_| ordinary),
        )?;
        if let Some(counted) = counted {
            self.authentication.count(counted);
        }
        let inner = match &checked.payload.state {
            PayloadState::Verified(bytes)
                if checked.malformed.is_none() && link.state != LinkState::Broken =>
            {
                Some(bytes.as_ref())
            }
            _ => None,
        };
        let index =
            if let (Some(payload), Some((head, range)), false) = (inner, &index_basis, forbidden) {
                index::check(
                    &envelope,
                    payload,
                    (self.registry, kind == Some(FrameType::StructuralIndex)),
                    head,
                    range,
                )
                .map(Some)
            } else {
                Ok(None)
            };
        debug_assert_eq!(self.next_position, position);
        if let Some(notice) = layout_notice {
            emit(Event::Sealing(notice));
        }
        self.next_position += 1;
        self.storage.frame(
            prefix.start(),
            prefix.end() - prefix.start(),
            kind,
            |finding| {
                emit(Event::Storage {
                    segment: self.ordinal,
                    finding,
                });
            },
        )?;
        if !envelope.transparent() {
            let passes = ordinary_item_passes(
                link.state,
                checked.malformed.is_some() || index.is_err(),
                checked.payload.stored,
                matches!(checked.payload.state, PayloadState::Verified(_)),
            );
            let span = EndExtent::kept(prefix, span_start).logical_span(&self.spans);
            if let Some(start) = span_start {
                self.spans.settle_item(start, span.end, passes);
            } else {
                self.spans.begin_item(prefix.start());
                self.spans.advance(original_frame(&envelope, prefix)?)?;
                self.spans.finish_item(passes);
            }
            if let Some(profile) = &mut self.profile_parity {
                if let Some(missing) = profile.advance(position, span) {
                    self.storage.hold_missing_spans(missing);
                }
                self.storage.due_spans(|position, count| {
                    emit(Event::Profile(ProfileViolation::stream(
                        self.ordinal,
                        StreamCheck::ParityMissing,
                        position,
                        count,
                    )));
                });
            }
        }
        let mut parity_findings = [None; 4];
        if let Some(check) = parity_check {
            if let Some(profile) = &mut self.profile_parity
                && let Some(span) = check.stream_profile_span(&envelope)
            {
                profile.parity(position, span);
            }
            let segment = self.ordinal;
            parity_findings = Self::report_parity(&mut self.spans, check);
            for finding in parity_findings.into_iter().flatten() {
                emit(Event::Parity {
                    segment,
                    position,
                    finding,
                });
            }
        }
        if link.effective_identifier.is_some()
            && let Some(cadence) = &mut self.cadence
            && let Some(finding) = cadence.frame(
                self.ordinal,
                position,
                commit.is_some_and(|commit| commit.valid),
            )
        {
            emit(Event::Profile(finding));
        }
        if self.registry.get() >= crate::v2::snapshot::transport::REGISTRY.get() {
            self.storage.snapshot.frame(
                prefix.start(),
                position,
                &self.opener,
                &envelope,
                crate::v2::snapshot::linked_payload(
                    link,
                    inner,
                    matches!(checked.payload.state, PayloadState::Unchecked(_)),
                    checked.payload.stored,
                    checked.malformed,
                ),
                commit.map(|c| c.valid),
            );
        }
        let segment = self.ordinal;
        if !signature_checks.is_empty() {
            emit(Event::Signatures {
                segment,
                position,
                checks: &signature_checks,
            });
        }
        record_frame_end(
            &mut self.file_end,
            envelope.transparent(),
            kind,
            commit,
            authenticates,
        );
        self.seal = self.seal.after_frame(
            commit.is_some_and(|check| check.valid),
            envelope.transparent(),
            kind.is_some_and(FrameType::is_closing_index),
            prefix.end(),
        );
        let event = |payload| Event::Frame {
            segment,
            position,
            offset: prefix.start(),
            length: prefix.end() - prefix.start(),
            frame_type: checked.frame_type,
            payload,
            link,
            commit,
            unknown_type: checked.unknown_type,
            stopped,
            stored: checked.payload.stored,
        };
        if kind != Some(FrameType::Sealed) {
            emit(event(PayloadOutcome::from(&checked.payload.state)));
        }
        let settled = |kind, index, status| Arrival {
            kind,
            segment,
            position,
            index,
            status,
            finality: ArrivalFinality::Settled,
        };
        if !matches!(&prepared_key, Some(Ok(_)))
            && let Some(id) = link.effective_identifier
        {
            emit(Event::Identifier(
                settled(ArrivalKind::Frame, 0, ArrivalStatus::Folded),
                id,
            ));
        }
        if fold != FrameFold::Folded {
            self.content.omit(
                &envelope,
                (
                    checked.kind,
                    checked.link.state,
                    checked.malformed.is_none()
                        && matches!(checked.payload.state, PayloadState::Verified(_)),
                ),
                &context.payload,
                &mut context.values,
                stopped,
            )?;
        }
        let mut skipped_rebuilds = Vec::new();
        let mut findings = FrameFindings {
            wire: checked
                .malformed
                .filter(|_| kind != Some(FrameType::Parity)),
            parity: parity_findings,
            ..FrameFindings::default()
        };
        match index {
            Ok(Some(index)) => {
                findings.index_mismatches = index.mismatches();
                for claim in findings.index_mismatches.into_iter().flatten() {
                    emit(Event::IndexMismatch {
                        segment,
                        position,
                        claim,
                    });
                }
                for (kind, bytes) in index.unverified.into_iter().flatten() {
                    let arrival = settled(
                        ArrivalKind::IndexClaim,
                        kind as u64,
                        ArrivalStatus::Unverified,
                    );
                    emit(Event::IndexClaim(arrival, kind, bytes));
                }
            }
            Ok(None) => {}
            Err(error) => {
                let finding = self.reject_content(
                    kind.expect("only a resolved closing index has index claims"),
                    position,
                    ReadFailure::Content(error),
                    emit,
                )?;
                findings.content = Some(finding);
                folded_stop |= finding.reason() == OpaqueReason::UnsupportedCritical;
                if !stopped || finding.reason() == OpaqueReason::Malformed {
                    fold = FrameFold::Opaque(finding.reason());
                }
            }
        }
        if forbidden {
            findings.mark_sealing_wire(crate::v2::sealing::FORBIDDEN_INDEX);
            fold = FrameFold::Opaque(OpaqueReason::Malformed);
        }
        if fold == FrameFold::NotContent
            && let Some(
                kind @ (FrameType::Summary | FrameType::StringIndex | FrameType::SourceIndex),
            ) = kind
            && link.state != LinkState::Broken
            && checked.malformed.is_none()
            && let Some(payload) = inner
            && let Some(failure) =
                envelope.index_error(kind, payload, ordinary, self.registry, &mut self.summaries)
        {
            let finding = self.reject_content(kind, position, failure, emit)?;
            findings.content = Some(finding);
            fold = FrameFold::Opaque(finding.reason());
        }
        let mut selection = if fold == FrameFold::NotContent
            && kind == Some(FrameType::Summary)
            && link.state != LinkState::Broken
            && checked.malformed.is_none()
            && let Some(payload) = inner
            && let Some(compared) = self.compare_summary(
                envelope.read_field(FrameField::Content),
                payload,
                ordinary,
                context.selection == Capture::Summary,
            )? {
            findings.summary_claims = compared.claims;
            FrameSelection::summary(
                compared.selection,
                ordinary,
                link.effective_identifier,
                &envelope,
                self.registry,
            )?
        } else {
            None
        };
        if fold == FrameFold::NotContent
            && kind == Some(FrameType::StringIndex)
            && link.state != LinkState::Broken
            && checked.malformed.is_none()
            && let Some(payload) = inner
        {
            (findings.index_claim, selection) = context.selection.compare_string_index(
                &self.summary_store,
                &envelope,
                payload,
                (segment, ordinary, link.effective_identifier),
                &self.direct.before(ordinary),
            )?;
            self.summary_store.retire_unit_frames(&self.summaries);
        }
        if fold == FrameFold::NotContent
            && kind == Some(FrameType::SourceIndex)
            && link.state != LinkState::Broken
            && checked.malformed.is_none()
            && let Some(payload) = inner
        {
            let (dictionary, fold) = self.content.comparison_context();
            (findings.index_claim, selection) = context.selection.compare_source_index(
                &self.summary_store,
                &envelope,
                payload,
                (segment, ordinary, link.effective_identifier),
                (
                    dictionary,
                    fold,
                    self.content.comparison_prefix(),
                    self.registry,
                ),
                &self.direct.before(ordinary),
            )?;
        }
        if fold == FrameFold::NotContent
            && let Some(kind @ (FrameType::StatePage | FrameType::Executable)) = kind
            && (kind == FrameType::StatePage || inner.is_some())
            && link.state != LinkState::Broken
            && checked.malformed.is_none()
            && let Some(failure) =
                envelope.working_state_error(kind, inner.unwrap_or_default(), self.registry)
        {
            let finding = self.reject_content(kind, position, failure, emit)?;
            findings.content = Some(finding);
            fold = FrameFold::Opaque(finding.reason());
        }
        let mut armed = false;
        if fold == FrameFold::NotContent
            && kind == Some(FrameType::Certification)
            && let Some(payload) = inner
        {
            match Self::admit_arrival(
                (&self.opener, self.registry),
                (prefix.start(), position),
                payload,
            ) {
                Ok(()) => armed = true,
                Err(cause) => {
                    let finding = self.reject_content(
                        FrameType::Certification,
                        position,
                        ReadFailure::Content(cause),
                        emit,
                    )?;
                    findings.content = Some(finding);
                    fold = FrameFold::Opaque(finding.reason());
                }
            }
        }
        let mut pending_key = None;
        let mut verdict = PayloadVerdict::read(&checked.payload.state);
        if fold == FrameFold::Folded
            && let (Some(kind), Some(bytes)) = (kind, inner)
        {
            let capture_units = context.selection.clear_units(kind);
            let options = ContentOptions {
                capture_units,
                compare_sources: true,
            };
            let mut observe = |input: Input<'_>| {
                let checks = self.content.observe(
                    position,
                    input,
                    options,
                    &mut context.values,
                    &mut context.formed,
                    |arrival, value| emit(Event::Arrival(arrival, value)),
                )?;
                let units = checks.unit_count;
                Ok((checks, units))
            };
            let mut suppression = kind == FrameType::Suppress;
            let mut inner_budget = inner_budget;
            let result = match kind {
                FrameType::Keys => prepared_key.ok_or(ReadFailure::MissingContent)?.map(|key| {
                    pending_key = Some(key);
                    None
                }),
                FrameType::Sealed => unsealed
                    .ok_or(ReadFailure::MissingContent)?
                    .and_then(|opened| {
                        self.seals.inspect(
                            opened,
                            &mut sealing::Scope {
                                inputs: context.sealing,
                                failures: &mut context.failures,
                                budget: inner_budget.as_mut().unwrap_or(&mut context.payload),
                                registry: self.registry,
                                opener: &self.opener,
                                ordinal: ordinary,
                            },
                            observe,
                        )
                    })
                    .map(|(inner, checks)| {
                        suppression = inner == InnerKind::Suppress;
                        context.visibility.folded_seal(suppression);
                        checks
                    }),
                _ => observe(Input {
                    kind,
                    content: envelope.read_field(FrameField::Content),
                    bytes,
                })
                .map(|(checks, _)| Some(checks)),
            };
            match result {
                Ok(checks) => {
                    if let Some(rows) = self.content.take_rows()
                        && rows.layout.frame_type() == kind
                    {
                        if context.selection == Capture::Summary && rows.complete {
                            selection = FrameSelection::rows(
                                kind,
                                ordinary,
                                Some(rows.layout.count()),
                                &envelope,
                                self.registry,
                            );
                        }
                        self.summary_store.retain_direct_rows(
                            (ordinary, payload_origin, kind),
                            rows.layout,
                            rows.scope,
                            rows.complete,
                        );
                    }
                    if self.registry >= crate::v2::snapshot::transport::REGISTRY {
                        self.summary_store.retain_forward_source(
                            ordinary,
                            kind,
                            self.content.take_source(),
                        );
                    }
                    if let Some(units) = self.content.take_units()
                        && units.kind == kind
                    {
                        let units = FrameSelection::retain_units(
                            &mut self.summary_store,
                            units,
                            (segment, ordinary),
                            payload_origin,
                            capture_units.then_some(bytes),
                        )?;
                        if units.is_some() {
                            selection = units;
                        }
                    }
                    if suppression {
                        self.authentication.count_folded_suppression(authenticates);
                    }
                    if let Some(mut checks) = checks {
                        skipped_rebuilds = findings.retain_content(&mut checks);
                        emit(Event::Content {
                            segment,
                            position,
                            checks,
                        });
                    }
                }
                Err(error) if matches!(kind, FrameType::Sealed | FrameType::Keys) => {
                    fold = sealing::refusal(error, &mut findings, &mut verdict)?;
                    folded_stop |= fold == FrameFold::Opaque(OpaqueReason::UnsupportedCritical);
                    self.content_stopped |= folded_stop;
                }
                Err(error) => {
                    let finding = self.reject_content(kind, position, error, emit)?;
                    findings.content = Some(finding);
                    folded_stop |= finding.reason() == OpaqueReason::UnsupportedCritical;
                    fold = FrameFold::Opaque(finding.reason());
                }
            }
        }
        if kind == Some(FrameType::Sealed) {
            emit(event(verdict.outcome()));
        }
        if self.registry >= crate::v2::snapshot::transport::REGISTRY {
            let usable = fold == FrameFold::Folded && link.state != LinkState::Broken;
            self.summary_store
                .frame(
                    ordinary,
                    class,
                    crate::v2::summary::Fact::of(kind, kind.is_none(), usable),
                )
                .map_err(ReadFailure::from)?;
        }
        let result = FrameFoldResult {
            class,
            closing_index: kind.is_some_and(FrameType::is_closing_index),
            authenticated: self.authentication.authenticated_frames(),
            segment,
            position,
            offset: prefix.start(),
            length: prefix.end() - prefix.start(),
            frame_type: checked.frame_type,
            state: fold,
            checks: FrameChecks {
                link: link.state,
                stored: checked.payload.stored,
                payload: verdict,
                commit,
                unknown_type: checked.unknown_type,
            },
            findings,
            signatures: signature_checks,
            skipped_rebuilds,
            selection,
        };
        if armed {
            self.carrier.arm(result.clone());
        }
        match pending_key {
            Some(Prepared::Key(key)) => self.seals.wait(key, result, link.effective_identifier),
            Some(Prepared::Settled(holds)) => {
                self.seals.ready(holds, result, link.effective_identifier);
            }
            None => emit(Event::Fold(result)),
        }
        for notice in notices {
            emit(Event::Sealing(notice));
        }
        self.seals
            .emit_findings(self.ordinal, |notice| emit(Event::Sealing(notice)));
        self.seals.index_fold(kind, fold);
        Ok((judged + newly_omitted + fold.left_out(), folded_stop))
    }
}
