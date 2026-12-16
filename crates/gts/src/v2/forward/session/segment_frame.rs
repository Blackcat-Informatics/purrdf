// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! One segment's frame observation, content rejection and parity report.

#[allow(
    clippy::wildcard_imports,
    reason = "this impl block shares every name the session module imports; the lint fires only outside test builds"
)]
use super::*;
use crate::v2::ContentError;
use crate::v2::certification::admission;

impl Segment {
    pub(super) fn progress(&self, damage: Option<Tail>) -> SegmentProgress {
        segment_progress(
            self.ordinal,
            &self.chain,
            &self.authentication,
            &self.spans,
            damage,
        )
    }

    pub(super) fn emit_publication(&self, end: u64, emit: &mut impl FnMut(Event<'_>)) {
        if let Some((valid_end, catalog)) = self.storage.snapshot.publication()
            && valid_end == end
        {
            emit(Event::SnapshotPublication {
                segment: self.ordinal,
                end,
                catalog,
            });
        }
    }
    pub(super) fn opaque_item(
        &mut self,
        prefix: &KeptPrefix,
        span_start: Option<u64>,
        classification: Result<u64, MalformedReason>,
        emit: &mut impl FnMut(Event<'_>),
    ) -> Result<u64, ReadFailure> {
        let omitted = self.judge_placement(false, emit);
        let segment = self.ordinal;
        let position = self.next_position;
        let offset = prefix.start();
        let length = prefix.end() - offset;
        self.storage.frame(offset, length, None, |finding| {
            emit(Event::Storage { segment, finding });
        })?;
        let extent = EndExtent::kept(prefix, span_start);
        if let Some(profile) = &mut self.profile_parity
            && let Some(missing) = profile.advance(position, extent.logical_span(&self.spans))
        {
            self.storage.hold_missing_spans(missing);
        }
        extent.record(&mut self.spans, false)?;
        self.content.mark_doubt();
        if Item::prefix_names_closing_hint(prefix.bytes()) {
            self.seal = self.seal.after_closing_hint(prefix.end());
        } else {
            self.file_end.observe_uncommitted();
            self.seal = Seal::Open;
        }
        self.next_position += 1;
        emit(Event::ItemFinding(ItemFinding {
            segment,
            position,
            offset,
            length,
            classification,
        }));
        match classification {
            Ok(code) => emit(Event::UnknownItem {
                segment,
                position,
                offset,
                code,
            }),
            Err(reason) => emit(Event::Opaque {
                segment,
                position,
                offset,
                reason,
            }),
        }
        Ok(omitted)
    }

    /// Judge a pending certification's placement at the next complete item:
    /// a frame, an opaque item or a storage item. A contrary item publishes
    /// the carrier's replacement record. Returns the omissions that adds.
    pub(super) fn judge_placement(
        &mut self,
        closing_commit: bool,
        emit: &mut impl FnMut(Event<'_>),
    ) -> u64 {
        let record = self.carrier.item(closing_commit);
        self.publish_misplaced(record, emit)
    }

    /// The segment ended at an opener: judge a certification that never
    /// received its commit. Returns the omissions that adds.
    pub(super) fn judge_segment_end(&mut self, emit: &mut impl FnMut(Event<'_>)) -> u64 {
        let record = self.carrier.segment_end();
        self.publish_misplaced(record, emit)
    }

    fn publish_misplaced(
        &self,
        record: Option<FrameFoldResult>,
        emit: &mut impl FnMut(Event<'_>),
    ) -> u64 {
        let Some(record) = record else {
            return 0;
        };
        emit(Event::MalformedContent {
            segment: self.ordinal,
            position: record.position,
            cause: admission::PLACEMENT,
        });
        emit(Event::FoldReplaced(record));
        1
    }

    /// Apply the generic carrier checks a certification can settle on
    /// arrival: the minimal header immediately before it at a nonzero
    /// offset, and its payload. Its commit and segment end are judged later.
    pub(super) fn admit_arrival(
        (opener, registry): (&Digest, NonZeroU64),
        (offset, position): (u64, u64),
        payload: &[u8],
    ) -> Result<(), ContentError> {
        let header = &crate::v2::snapshot::transport::HEADER;
        let minimal = || purrdf_hash::blake3::derive_key(crate::v2::header::HEADER_CONTEXT, header);
        let header_offset = offset
            .checked_sub(header.len() as u64)
            .filter(|&start| start != 0 && position == 1 && *opener == minimal())
            .ok_or(ContentError::Malformed(admission::PLACEMENT))?;
        admission::check_payload(payload, header_offset, registry)
    }

    pub(super) fn end_chain(&self) -> Result<EndChain<'_>, ReadFailure> {
        Ok(EndChain {
            seals: self.seals.snapshot()?,
            chain: self.chain.clone(),
            lineage_ordinal: self.lineage_ordinal,
            registry: self.registry,
            ordinal: self.ordinal,
            next_position: self.next_position,
            opener: self.opener,
            authentication: self.authentication.clone(),
            parity: ParityHistory::new(self.opener),
            preceding_parity: Some(&self.parity),
            content_stopped: self.content_stopped,
            content: self.content.suffix(),
            spans: self.spans.snapshot()?,
            file_end: self.file_end,
            storage: self.storage.snapshot(),
            cadence: self.cadence,
            profile_parity: self.profile_parity,
            base_direct: &self.direct,
            direct: self.direct.continuation(),
            carrier: self.carrier.clone(),
        })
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
        let ItemLocation {
            position,
            prefix,
            span_start,
        } = location;
        let judged = self.judge_placement(admission::closing_commit(&envelope), emit);
        let wire = envelope.check_wire_with_link(link, self.registry);
        let payload = match evidence {
            FramePayload::Checked(prepared) => prepared.restore(&envelope)?,
            FramePayload::Stored(stored) => {
                context
                    .decode_errors
                    .checked(envelope.check_decoded_payload(
                        wire.payload,
                        stored,
                        &mut context.payload,
                        &self.direct.before(self.chain.next_ordinary()),
                    ))?
            }
        };
        let checked = envelope.finish_prepared(&wire, payload, &context.payload);
        context
            .visibility
            .observe(checked.frame_type, Some(self.registry));
        let kind = checked.kind;
        let newly_omitted = self
            .seals
            .layout(self.registry, self.ordinal, kind, |notice| {
                emit(Event::Sealing(notice));
            });
        let forbidden = self.seals.forbids(kind);
        debug_assert_eq!(self.next_position, position);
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
        let stopped = self.content_stopped;
        self.content_stopped |= matches!(checked.unknown_type, Some(UnknownFrameType::Critical(_)));
        let inner = match &checked.payload.state {
            PayloadState::Verified(bytes)
                if checked.malformed.is_none() && link.state != LinkState::Broken =>
            {
                Some(bytes.as_ref())
            }
            _ => None,
        };
        let index =
            if let (Some(kind @ (FrameType::Index | FrameType::StructuralIndex)), Some(payload)) =
                (kind, inner)
                && !forbidden
            {
                index::check(
                    &envelope,
                    payload,
                    (self.registry, kind == FrameType::StructuralIndex),
                    self.chain.head(),
                    self.chain.range(),
                )
                .map(Some)
            } else {
                Ok(None)
            };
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
        let mut parity_unknown = false;
        let mut parity_findings = [None; 4];
        if kind == Some(FrameType::Parity) {
            let check = self.parity.inspect(
                &envelope,
                &checked,
                self.chain.head(),
                self.registry,
                stopped,
            )?;
            let check = self.parity.record(check);
            parity_unknown = matches!(check, ParityCheck::UnknownGeometry { .. });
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
        let ordinary = self.chain.range().count().get() - 1;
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
        let (signature_checks, authenticates) = if let Some(id) = link.effective_identifier {
            let scope = SignatureScope {
                registry: self.registry,
                header: &self.opener,
                identifier: &id,
                ordinary,
                run_start: self.authentication.run_start,
                link_holds: link.state != LinkState::Broken,
                eligible: kind != Some(FrameType::Commit)
                    || commit.is_some_and(|commit| commit.valid),
            };
            let fields = (checked.signatures_valid
                && context
                    .payload
                    .admits_content(envelope.field_length(FrameField::Signatures)))
            .then(|| envelope.read_field(FrameField::Signatures));
            self.authentication
                .record_frame(&context.signatures, fields, scope, kind)?
        } else {
            (Vec::new(), false)
        };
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
        let mut fold = FrameFold::checked(
            &wire,
            checked.malformed.is_some(),
            ParityPayload::from(&checked.payload.state),
            stopped,
            &envelope,
            parity_unknown,
        );
        let prepared_key = if fold == FrameFold::Folded && kind == Some(FrameType::Keys) {
            inner.map(|bytes| {
                self.seals
                    .prepare(position, self.registry, &envelope, bytes, context.sealing)
            })
        } else {
            None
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
                let finding =
                    self.reject_content(&envelope, position, ReadFailure::Content(error), emit)?;
                findings.content = Some(finding);
                if !stopped || finding.reason() == OpaqueReason::Malformed {
                    fold = FrameFold::Opaque(finding.reason());
                }
            }
        }
        if forbidden {
            findings.mark_sealing_wire(crate::v2::sealing::FORBIDDEN_INDEX);
            fold = FrameFold::Opaque(OpaqueReason::Malformed);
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
                        &envelope,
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
        self.seals.note_envelope(
            &envelope,
            self.registry,
            link.effective_identifier.map(|_| ordinary),
        )?;
        if fold == FrameFold::Folded
            && let (Some(kind), Some(bytes)) = (kind, inner)
        {
            let mut observe = |input: Input<'_>| {
                let checks = self.content.observe(
                    position,
                    input,
                    &mut context.values,
                    &mut context.formed,
                    |arrival, value| emit(Event::Arrival(arrival, value)),
                )?;
                let units = checks.unit_count;
                Ok((checks, units))
            };
            let mut suppression = kind == FrameType::Suppress;
            let result = match kind {
                FrameType::Keys => prepared_key.ok_or(ReadFailure::MissingContent)?.map(|key| {
                    pending_key = Some(key);
                    None
                }),
                FrameType::Sealed => self
                    .seals
                    .open(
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
                        observe,
                    )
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
                    self.content_stopped |=
                        fold == FrameFold::Opaque(OpaqueReason::UnsupportedCritical);
                }
                Err(error) => {
                    let finding = self.reject_content(&envelope, position, error, emit)?;
                    findings.content = Some(finding);
                    fold = FrameFold::Opaque(finding.reason());
                }
            }
        }
        if kind == Some(FrameType::Sealed) {
            emit(event(verdict.outcome()));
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
        };
        if armed {
            self.carrier.arm(result.clone());
        }
        if let Some(key) = pending_key {
            self.seals.wait(key, result, link.effective_identifier);
        } else {
            emit(Event::Fold(result));
        }
        self.seals
            .emit_findings(self.ordinal, |notice| emit(Event::Sealing(notice)));
        self.seals.index_fold(kind, fold);
        Ok(judged + newly_omitted + fold.left_out())
    }

    fn reject_content(
        &mut self,
        frame: &FrameEnvelope<'_>,
        position: u64,
        failure: ReadFailure,
        emit: &mut impl FnMut(Event<'_>),
    ) -> Result<ContentFinding, ReadFailure> {
        let segment = self.ordinal;
        let critical = frame.read_field(FrameField::Critical).boolean()?;
        let finding = ContentFinding::read(failure, critical)?;
        match finding {
            ContentFinding::Malformed(cause) => emit(Event::MalformedContent {
                segment,
                position,
                cause,
            }),
            ContentFinding::Unknown { kind, offset } => {
                self.content_stopped |= matches!(kind, UnknownFrameType::Critical(_));
                emit(Event::UnknownContent {
                    segment,
                    position,
                    kind,
                    offset,
                });
            }
            ContentFinding::FormedCapacity(requested_total) => emit(Event::FormedCapacity {
                segment,
                position,
                requested_total,
            }),
        }
        Ok(finding)
    }

    pub(super) fn report_parity(
        spans: &mut SpanHistory<'_>,
        check: ParityCheck<'_>,
    ) -> [Option<ParityFindingKind>; 4] {
        use ParityFindingKind as Kind;
        let mut findings = [None; 4];
        let mut slots = findings.iter_mut();
        let mut report = |finding| {
            *slots
                .next()
                .expect("a parity check reports at most four findings") = Some(finding);
        };
        if !matches!(check, ParityCheck::UnknownGeometry { .. }) {
            spans.judged_parity();
        }
        match check {
            ParityCheck::Damaged => report(Kind::Damaged),
            ParityCheck::Unchecked(refusal) => report(Kind::Unchecked(refusal)),
            ParityCheck::UnknownGeometry { code, report: true } => {
                report(Kind::UnknownGeometry(code));
            }
            ParityCheck::UnknownGeometry { .. } => {}
            ParityCheck::Table {
                table,
                payload_damaged,
            } => {
                if payload_damaged {
                    report(Kind::Damaged);
                }
                if !spans.placement(&table) {
                    report(Kind::Stale);
                    return findings;
                }
                let Some((mismatches, unexplained)) = spans.check(&table) else {
                    return findings;
                };
                let data = mismatches.data_shards().count();
                let parity = mismatches.parity_shards().count();
                if data != 0 {
                    report(Kind::DataMismatch(data));
                }
                if parity != 0 {
                    report(Kind::ParityMismatch(parity));
                }
                if unexplained != 0 {
                    if unexplained == data {
                        report(Kind::Stale);
                        return findings;
                    }
                    report(Kind::Unexplained(unexplained));
                }
                spans.use_span(table.span().end);
            }
        }
        findings
    }
}
