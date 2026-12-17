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
            summaries: self.summaries,
            summary_store: crate::v2::summary::Store::after(&self.summary_store),
        })
    }

    pub(super) fn reject_content(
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
