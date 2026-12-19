// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Retain selection evidence from settled forward results over an immutable image.

use core::num::{NonZeroU64, NonZeroUsize};
use core::ops::Range;

use purrdf_lex::allocation::try_boxed;

use super::session::{EndEvent, EndOutput};
use super::{Event, FrameFoldResult, SegmentOpener, Stream, Tail};
use crate::v2::fields::push;
use crate::v2::read::summary_read::{SummaryRow, SummarySegment};
use crate::v2::summary::{EvidenceEntries, MembershipPayload};
use crate::v2::{
    DIGEST_LENGTH, FrameEnvelope, FrameField, FrameSignatures, FrameType, ReadFailure, ReadLimits,
    SignatureCheck, SignatureInputs, SummaryEvidence, SummaryRead,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Capture {
    None,
    Summary,
}

/// Metadata produced by the fold before the retained frame bytes are released.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum FrameSelection {
    Rows {
        position: u64,
        count: u64,
        kind: FrameType,
        reference: Option<u64>,
    },
    Summary(Box<PendingSummary>),
}

impl FrameSelection {
    pub(super) fn rows(
        kind: FrameType,
        position: u64,
        count: Option<u64>,
        envelope: &FrameEnvelope<'_>,
        registry: NonZeroU64,
    ) -> Option<Self> {
        matches!(
            kind,
            FrameType::Quads
                | FrameType::ReifierBindings
                | FrameType::Annotations
                | FrameType::EmptyGraphs
        )
        .then_some(())?;
        Some(Self::Rows {
            position,
            count: count?,
            kind,
            reference: envelope.payload_wire(registry).reference_position(),
        })
    }

    pub(super) fn summary(
        selection: Option<((u64, u64), EvidenceEntries)>,
        position: u64,
        identifier: Option<[u8; DIGEST_LENGTH]>,
        envelope: &FrameEnvelope<'_>,
        registry: NonZeroU64,
    ) -> Result<Option<Self>, ReadFailure> {
        let Some((interval, entries)) = selection else {
            return Ok(None);
        };
        let field = FrameField::Payload;
        let encoded = envelope.field(field);
        let body = envelope.read_field(field).bytes()?;
        let end = envelope.start(field) + encoded.len();
        Ok(Some(Self::Summary(try_boxed(PendingSummary {
            position,
            identifier,
            interval,
            entries,
            stored: end - body.len()..end,
            compressed: envelope.payload_wire(registry).compressed_length(),
        })?)))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct PendingSummary {
    position: u64,
    identifier: Option<[u8; DIGEST_LENGTH]>,
    interval: (u64, u64),
    entries: EvidenceEntries,
    stored: Range<usize>,
    compressed: Option<u64>,
}

impl PendingSummary {
    fn bind(
        self,
        bytes: &[u8],
        segment: u64,
        offset: usize,
    ) -> Result<SummaryEvidence<'_>, ReadFailure> {
        let start = offset
            .checked_add(self.stored.start)
            .ok_or(ReadFailure::MissingContent)?;
        let end = offset
            .checked_add(self.stored.end)
            .ok_or(ReadFailure::MissingContent)?;
        let bytes = bytes.get(start..end).ok_or(ReadFailure::MissingContent)?;
        let payload = self
            .compressed
            .map_or(MembershipPayload::Plain(bytes), |decoded| {
                MembershipPayload::Zstd { bytes, decoded }
            });
        Ok(SummaryEvidence::new(
            (segment, self.position, offset, self.identifier),
            self.interval,
            self.entries,
            payload,
        ))
    }
}

pub(super) struct SelectionRecord {
    pub(super) segment: u64,
    pub(super) position: u64,
    pub(super) offset: u64,
    pub(super) selection: Option<FrameSelection>,
    pub(super) signatures: Vec<SignatureCheck>,
}

#[derive(Default)]
pub(super) struct SettledSelection {
    pub(super) segments: Vec<SummarySegment>,
    pub(super) frames: Vec<SelectionRecord>,
}

impl SettledSelection {
    fn opener(&mut self, opener: SegmentOpener) -> Result<(), ReadFailure> {
        if let Some(prior) = self.segments.last_mut() {
            prior.end = match opener.preceding_damage {
                Some(Tail::Torn { offset, .. }) => offset,
                _ => opener.offset,
            };
        }
        push(
            &mut self.segments,
            SummarySegment {
                ordinal: opener.segment,
                start: opener.offset,
                end: opener.offset,
            },
        )?;
        Ok(())
    }

    fn frame(&mut self, frame: FrameFoldResult, replacement: bool) -> Result<(), ReadFailure> {
        let take = frame.selection.is_some() || !frame.signatures.is_empty();
        let retained = replacement
            .then(|| {
                self.frames
                    .iter()
                    .rposition(|old| (old.segment, old.position) == (frame.segment, frame.position))
            })
            .flatten();
        if !take {
            if let Some(index) = retained {
                self.frames.swap_remove(index);
            }
            return Ok(());
        }
        let record = SelectionRecord {
            segment: frame.segment,
            position: frame.position,
            offset: frame.offset,
            selection: frame.selection,
            signatures: frame.signatures,
        };
        if let Some(index) = retained {
            self.frames[index] = record;
        } else {
            push(&mut self.frames, record)?;
        }
        Ok(())
    }

    fn into_summary(
        self,
        bytes: &[u8],
        limits: ReadLimits,
    ) -> Result<SummaryRead<'_>, ReadFailure> {
        let mut summaries = Vec::new();
        let mut rows = Vec::new();
        let mut signatures = Vec::new();
        for record in self.frames {
            let SelectionRecord {
                segment,
                position,
                offset,
                selection,
                signatures: checks,
            } = record;
            match selection {
                Some(FrameSelection::Rows {
                    position,
                    count,
                    kind,
                    reference,
                }) => {
                    push(
                        &mut rows,
                        SummaryRow {
                            segment,
                            position,
                            offset,
                            count,
                            kind,
                            reference,
                        },
                    )?;
                }
                Some(FrameSelection::Summary(summary)) => {
                    push(
                        &mut summaries,
                        summary.bind(bytes, segment, offset as usize)?,
                    )?;
                }
                None => {}
            }
            if !checks.is_empty() {
                push(
                    &mut signatures,
                    FrameSignatures {
                        segment,
                        position: position as usize,
                        offset: offset as usize,
                        checks,
                    },
                )?;
            }
        }
        SummaryEvidence::authorize(&mut summaries, &signatures);
        Ok(SummaryRead::from_evidence(
            bytes,
            limits,
            summaries,
            self.segments,
            rows,
        ))
    }
}

impl SettledSelection {
    pub(super) fn read(
        bytes: &[u8],
        fragment_bytes: NonZeroUsize,
        limits: ReadLimits,
        signatures: SignatureInputs<'_>,
        capture: Capture,
    ) -> Result<Self, ReadFailure> {
        let mut stream = Stream::with_work(limits.second_generation, limits.work, signatures, None);
        stream.omit_legacy_bytes();
        stream.capture_selection(capture);

        let mut selection = Self::default();
        for fragment in bytes.chunks(fragment_bytes.get()) {
            let mut admission = Ok(());
            stream.feed(fragment, |event| {
                if admission.is_ok() {
                    admission = match event {
                        Event::Opener(opener) => selection.opener(opener),
                        Event::Fold(frame) => selection.frame(frame, false),
                        Event::FoldReplaced(frame) => selection.frame(frame, true),
                        _ => Ok(()),
                    };
                }
            })?;
            admission?;
        }
        if stream.has_legacy_input() {
            return Ok(Self::default());
        }
        let mut admission = Ok(());
        let mut emit = |event| {
            if admission.is_ok() {
                admission = match event {
                    EndEvent::Opener(opener) => selection.opener(opener),
                    EndEvent::Frame(frame) => selection.frame(frame, false),
                    EndEvent::Replaced(frame) => selection.frame(frame, true),
                    _ => Ok(()),
                };
            }
        };
        let mut output = EndOutput::new(&mut emit);
        output.capture_selection(capture);
        let point = stream.observe_end_with(&mut output)?.point;
        admission?;
        if !point.end || point.position != bytes.len() as u64 || point.tail.is_some() {
            return Ok(Self::default());
        }
        if let Some(last) = selection.segments.last_mut() {
            last.end = bytes.len() as u64;
        }
        selection
            .frames
            .sort_unstable_by_key(|frame| (frame.segment, frame.position));
        Ok(selection)
    }
}

impl<'a> SummaryRead<'a> {
    /// Obtain reusable selection evidence from a completed forward read.
    ///
    /// The stream receives consecutive fragments of this exact immutable
    /// image, each limited to `fragment_bytes`. The final observation
    /// settles any held frame and reuses the signature checks from that
    /// read. The stream applies the second-generation capacity and work
    /// credit fields of `limits`. An incomplete or legacy read grants no
    /// selection evidence.
    ///
    /// # Errors
    /// Returns a native forward-read or evidence allocation failure.
    pub fn read_forward(
        bytes: &'a [u8],
        fragment_bytes: NonZeroUsize,
        limits: ReadLimits,
        signatures: SignatureInputs<'_>,
    ) -> Result<Self, ReadFailure> {
        SettledSelection::read(bytes, fragment_bytes, limits, signatures, Capture::Summary)?
            .into_summary(bytes, limits)
    }
}
