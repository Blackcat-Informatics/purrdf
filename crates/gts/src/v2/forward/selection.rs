// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Retain selection evidence from settled forward results over an immutable image.

#[cfg(test)]
mod tests;

use core::num::{NonZeroU64, NonZeroUsize};
use core::ops::Range;
use std::borrow::Cow;

use purrdf_lex::allocation::try_boxed;

use super::content::RetainedUnits;
use super::session::{EndEvent, EndOutput};
use super::{ContentFinding, Event, FrameFoldResult, PayloadVerdict, SegmentOpener, Stream, Tail};
use crate::v2::fields::{copy_bytes, push};
use crate::v2::rdf::dictionary::DictionaryPrefix;
use crate::v2::read::binding_sources::{
    SourceEvidence, SourceFamilies, SourceIndexRead, authorize,
};
use crate::v2::read::dictionary_sources::RetainedParents;
use crate::v2::read::substrings::Substrings;
use crate::v2::read::summary_read::{SummaryRow, SummarySegment};
use crate::v2::sealing::SealingInputs;
use crate::v2::stored_reference::ReferenceTargets;
use crate::v2::summary::{
    EvidenceEntries, MembershipPayload, Occurrence, ParentCapture, Store, UnitClaim,
    compare_source_index_with_parents, compare_string_index_frame, source_claim,
};
use crate::v2::{
    DIGEST_LENGTH, FrameEnvelope, FrameField, FrameSignatures, FrameType, PayloadRefusal, RdfFold,
    ReadFailure, ReadLimits, SegmentDictionary, SignatureCheck, SignatureInputs, SourceIndexEntry,
    SourceIndexFamily, SubstringTarget, SummaryClaim, SummaryEvidence, SummaryRead, ValueName,
    WholeSubstringRead,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Capture {
    None,
    Summary,
    Substring,
    SourceIndex(SourceFamilies, u64),
}

impl Capture {
    pub(super) fn clear_units(self, kind: FrameType) -> bool {
        self == Self::Substring
            && matches!(kind, FrameType::Blob | FrameType::Chunk | FrameType::Pack)
    }

    pub(super) fn compare_string_index(
        self,
        store: &Store<'_>,
        envelope: &FrameEnvelope<'_>,
        payload: &[u8],
        (segment, position, identifier): (u64, u64, Option<[u8; DIGEST_LENGTH]>),
        targets: &impl ReferenceTargets,
    ) -> Result<(Option<SummaryClaim>, Option<FrameSelection>), ReadFailure> {
        let claim = compare_string_index_frame(
            store,
            envelope.read_field(FrameField::Content),
            payload,
            position,
            |claim, _| store.body(claim, targets),
        );
        let selection = if self == Self::Substring {
            FrameSelection::string_index(envelope, claim, segment, position, identifier)?
        } else {
            None
        };
        Ok((claim, selection))
    }

    pub(super) fn compare_source_index(
        self,
        store: &Store<'_>,
        envelope: &FrameEnvelope<'_>,
        payload: &[u8],
        (segment, position, identifier): (u64, u64, Option<[u8; DIGEST_LENGTH]>),
        context: (
            &SegmentDictionary,
            &RdfFold,
            Option<DictionaryPrefix<'_>>,
            NonZeroU64,
        ),
        targets: &impl ReferenceTargets,
    ) -> Result<(Option<SummaryClaim>, Option<FrameSelection>), ReadFailure> {
        let content = envelope.read_field(FrameField::Content);
        let Some((family, interval)) = source_claim(content) else {
            return Ok((None, None));
        };
        let requested = if let (Self::SourceIndex(families, bytes), Some(identifier)) =
            (self, identifier)
            && let Some(requested) = families.requested(family)
        {
            Some((requested, bytes, identifier))
        } else {
            None
        };
        let mut parents = requested
            .filter(|(family, _, _)| *family == SourceIndexFamily::Dictionary)
            .map(|(_, bytes, _)| ParentCapture::new(bytes));
        let claim = compare_source_index_with_parents(
            store,
            family,
            interval,
            payload,
            position,
            context,
            (targets, parents.as_mut()),
        )?;
        let evidence = if let Some((requested, bytes, identifier)) = requested
            && let Some(entry) = SourceIndexEntry::admitted(
                (segment, position, identifier),
                requested,
                content,
                interval,
                claim,
            ) {
            // Keep the payload checked at settlement, including after link
            // healing or a replay.
            let verified = (claim == SummaryClaim::Verified)
                .then(|| copy_bytes(payload))
                .transpose()?;
            let parents = if verified.is_some()
                && let Some(definitions) = parents.and_then(ParentCapture::into_entries)
            {
                RetainedParents::capture(
                    definitions,
                    (context.1, context.2.map(|p| p.fold)),
                    bytes,
                )?
            } else {
                None
            };
            Some(FrameSelection::SourceIndex(try_boxed(
                PendingSourceIndex {
                    entry,
                    verified,
                    parents,
                },
            )?))
        } else {
            None
        };
        Ok((Some(claim), evidence))
    }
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
    Units(Vec<(SubstringTarget, Vec<u8>)>),
    StringIndex(Box<PendingStringIndex>),
    SourceIndex(Box<PendingSourceIndex>),
}

impl FrameSelection {
    pub(super) fn retain_units(
        store: &mut Store<'_>,
        units: RetainedUnits,
        (segment, position): (u64, u64),
        origin: u64,
        capture: Option<&[u8]>,
    ) -> Result<Option<Self>, ReadFailure> {
        let selection = match capture {
            Some(payload) => Self::units(&units, segment, position, payload)?,
            None => None,
        };
        store.retain_unit_frame(position, origin, units.kind, units.members)?;
        Ok(selection)
    }

    fn units(
        units: &RetainedUnits,
        segment: u64,
        position: u64,
        payload: &[u8],
    ) -> Result<Option<Self>, ReadFailure> {
        let mut bodies = Vec::new();
        for (member, (occurrence, range)) in units.members.iter().enumerate() {
            if let (Occurrence::Verified { digest, length }, Some(range)) = (*occurrence, range) {
                let target = SubstringTarget {
                    segment,
                    position,
                    member: (units.kind == FrameType::Pack).then_some(member as u64),
                    name: ValueName { digest, length },
                };
                let bytes = payload
                    .get(range.clone())
                    .ok_or(ReadFailure::MissingContent)?;
                push(&mut bodies, (target, copy_bytes(bytes)?))?;
            }
        }
        Ok((!bodies.is_empty()).then_some(Self::Units(bodies)))
    }

    fn string_index(
        envelope: &FrameEnvelope<'_>,
        claim: Option<SummaryClaim>,
        segment: u64,
        position: u64,
        identifier: Option<[u8; DIGEST_LENGTH]>,
    ) -> Result<Option<Self>, ReadFailure> {
        let (Some(SummaryClaim::Verified), Some(identifier)) = (claim, identifier) else {
            return Ok(None);
        };
        let claim = UnitClaim::read(envelope.read_field(FrameField::Content))
            .ok_or(ReadFailure::MissingContent)?;
        let digest = claim
            .digest
            .try_into()
            .map_err(|_| ReadFailure::MissingContent)?;
        let field = FrameField::Payload;
        let admitted = envelope.read_field(field).bytes()?;
        let end = envelope.start(field) + envelope.field(field).len();
        Ok(Some(Self::StringIndex(try_boxed(PendingStringIndex {
            target: SubstringTarget {
                segment,
                position: claim.target,
                member: claim.member,
                name: ValueName {
                    digest,
                    length: claim.length,
                },
            },
            position,
            identifier,
            attested: claim.attested,
            stored: end - admitted.len()..end,
            admitted: copy_bytes(admitted)?,
        })?)))
    }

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
pub(super) struct PendingStringIndex {
    target: SubstringTarget,
    position: u64,
    identifier: [u8; DIGEST_LENGTH],
    attested: bool,
    stored: Range<usize>,
    admitted: Vec<u8>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct PendingSourceIndex {
    entry: SourceIndexEntry,
    verified: Option<Vec<u8>>,
    parents: Option<RetainedParents>,
}

impl PendingSourceIndex {
    fn parent_bytes(&self) -> u64 {
        self.parents.as_ref().map_or(0, RetainedParents::bytes)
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
    capacity_refused: bool,
}

impl SelectionRecord {
    fn keep_signatures(
        &mut self,
        signatures: &mut Vec<FrameSignatures>,
    ) -> Result<(), ReadFailure> {
        if !self.signatures.is_empty() {
            push(
                signatures,
                FrameSignatures {
                    segment: self.segment,
                    position: self.position as usize,
                    offset: self.offset as usize,
                    checks: std::mem::take(&mut self.signatures),
                },
            )?;
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct SettledSelection {
    pub(super) segments: Vec<SummarySegment>,
    pub(super) frames: Vec<SelectionRecord>,
    parent_bytes: u64,
    noncurrent_opener: bool,
}

impl SettledSelection {
    fn opener(&mut self, opener: SegmentOpener) -> Result<(), ReadFailure> {
        // Only current segments can supply clear bodies. If any opener
        // fails, discard all interval and index evidence at settlement.
        if !opener.state.current() {
            self.noncurrent_opener = true;
            return Ok(());
        }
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

    fn frame(
        &mut self,
        frame: FrameFoldResult,
        replacement: bool,
        capture: Capture,
    ) -> Result<(), ReadFailure> {
        let capacity_refused = matches!(capture, Capture::SourceIndex(..) | Capture::Substring)
            && (matches!(
                frame.checks.payload,
                PayloadVerdict::Unchecked(PayloadRefusal::TotalDecoded(_))
            ) || matches!(
                frame.findings.content,
                Some(ContentFinding::FormedCapacity(_))
            ));
        let take = frame.selection.is_some() || !frame.signatures.is_empty() || capacity_refused;
        let retained = replacement
            .then(|| {
                self.frames
                    .iter()
                    .rposition(|old| (old.segment, old.position) == (frame.segment, frame.position))
            })
            .flatten();
        if let Some(index) = retained
            && let Some(FrameSelection::SourceIndex(source)) = &self.frames[index].selection
        {
            self.parent_bytes -= source.parent_bytes();
        }
        if !take {
            if let Some(index) = retained {
                self.frames.swap_remove(index);
            }
            return Ok(());
        }
        let mut record = SelectionRecord {
            segment: frame.segment,
            position: frame.position,
            offset: frame.offset,
            selection: frame.selection,
            signatures: frame.signatures,
            capacity_refused,
        };
        if let Capture::SourceIndex(_, limit) = capture
            && let Some(FrameSelection::SourceIndex(source)) = &mut record.selection
        {
            if source.parent_bytes() <= limit - self.parent_bytes {
                self.parent_bytes += source.parent_bytes();
            } else {
                source.parents = None;
            }
        }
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
        for mut record in self.frames {
            record.keep_signatures(&mut signatures)?;
            let SelectionRecord {
                segment,
                offset,
                selection,
                ..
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
                _ => {}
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

    fn into_substrings<'a>(
        self,
        bytes: &'a [u8],
        limits: ReadLimits,
        audience: &'a [u8],
    ) -> Result<WholeSubstringRead<'a>, ReadFailure> {
        let mut evidence = Substrings::default();
        let mut scans_only = self.noncurrent_opener;
        let mut signatures = Vec::new();
        for mut record in self.frames {
            scans_only |= record.capacity_refused;
            record.keep_signatures(&mut signatures)?;
            match record.selection {
                Some(FrameSelection::Units(units)) => {
                    for (target, body) in units {
                        evidence.record_retained_unit(target, Cow::Owned(body))?;
                    }
                }
                Some(FrameSelection::StringIndex(index)) => {
                    let offset = record.offset as usize;
                    let start = offset.checked_add(index.stored.start);
                    let end = offset.checked_add(index.stored.end);
                    let payload = start
                        .zip(end)
                        .and_then(|(start, end)| bytes.get(start..end));
                    if let Some(payload) = payload.filter(|payload| *payload == index.admitted) {
                        evidence.record_index(
                            index.target,
                            index.position,
                            index.identifier,
                            payload,
                            index.attested,
                        );
                    }
                }
                _ => {}
            }
        }
        if scans_only {
            evidence.scans_only(self.segments.iter().map(|segment| segment.ordinal));
        }
        Ok(WholeSubstringRead::from_forward(
            audience,
            limits,
            evidence,
            &signatures,
        ))
    }

    fn into_sources(
        self,
        limits: ReadLimits,
        audience: &[u8],
    ) -> Result<SourceIndexRead<'_>, ReadFailure> {
        if self.frames.iter().any(|record| record.capacity_refused) {
            return Ok(SourceIndexRead::from_evidence(audience, limits, Vec::new()));
        }
        let mut entries = Vec::new();
        let mut signatures = Vec::new();
        for mut record in self.frames {
            record.keep_signatures(&mut signatures)?;
            if let Some(FrameSelection::SourceIndex(index)) = record.selection {
                let mut evidence = SourceEvidence::new(
                    index.entry,
                    record.offset as usize,
                    index.verified.map(Cow::Owned),
                );
                evidence.parents = index.parents;
                push(&mut entries, evidence)?;
            }
        }
        authorize(&mut entries, &signatures);
        Ok(SourceIndexRead::from_evidence(audience, limits, entries))
    }
}

impl SettledSelection {
    pub(super) fn read(
        bytes: &[u8],
        fragment_bytes: NonZeroUsize,
        limits: ReadLimits,
        signatures: SignatureInputs<'_>,
        sealing: Option<&SealingInputs>,
        capture: Capture,
    ) -> Result<Self, ReadFailure> {
        let mut stream =
            Stream::with_work(limits.second_generation, limits.work, signatures, sealing)
                .with_nesting_depth(limits.second_generation_nesting_depth);
        stream.omit_legacy_bytes();
        stream.capture_selection(capture);

        let mut selection = Self::default();
        for fragment in bytes.chunks(fragment_bytes.get()) {
            let mut admission = Ok(());
            stream.feed(fragment, |event| {
                if admission.is_ok() {
                    admission = match event {
                        Event::Opener(opener) => selection.opener(opener),
                        Event::Fold(frame) => selection.frame(frame, false, capture),
                        Event::FoldReplaced(frame) => selection.frame(frame, true, capture),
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
                    EndEvent::Frame(frame) => selection.frame(frame, false, capture),
                    EndEvent::Replaced(frame) => selection.frame(frame, true, capture),
                    _ => Ok(()),
                };
            }
        };
        let mut output = EndOutput::new(&mut emit);
        output.capture_selection(capture);
        let point = stream.observe_end_with(&mut output)?.point;
        admission?;
        if (selection.noncurrent_opener && capture != Capture::Substring)
            || !point.end
            || point.position != bytes.len() as u64
            || point.tail.is_some()
        {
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

pub(in crate::v2) fn read_source_indexes<'a>(
    bytes: &'a [u8],
    fragment_bytes: NonZeroUsize,
    limits: ReadLimits,
    signatures: SignatureInputs<'_>,
    sealing: Option<&SealingInputs>,
    audience: &'a [u8],
    families: impl Into<SourceFamilies>,
) -> Result<SourceIndexRead<'a>, ReadFailure> {
    SettledSelection::read(
        bytes,
        fragment_bytes,
        limits,
        signatures,
        sealing,
        Capture::SourceIndex(
            families.into(),
            limits.second_generation.payload.decoded_bytes_per_read,
        ),
    )?
    .into_sources(limits, audience)
}

impl<'a> SourceIndexRead<'a> {
    /// Read consecutive fragments and retain all six source families.
    /// The caller authenticates the audience. Only complete framing yields a
    /// directory. Each probe uses the settled postings and signature checks
    /// for this image. A directory does not establish visibility.
    ///
    /// # Errors
    /// Returns the native forward-read or evidence allocation failure.
    pub fn prepare_forward(
        bytes: &'a [u8],
        fragment_bytes: NonZeroUsize,
        limits: ReadLimits,
        signatures: SignatureInputs<'_>,
        sealing: Option<&SealingInputs>,
        audience: &'a [u8],
    ) -> Result<Self, ReadFailure> {
        read_source_indexes(
            bytes,
            fragment_bytes,
            limits,
            signatures,
            sealing,
            audience,
            SourceFamilies::All,
        )
    }
}

impl<'a> SummaryRead<'a> {
    /// Obtain reusable selection evidence from a completed forward read.
    ///
    /// The stream receives consecutive fragments of this exact immutable
    /// image, each limited to `fragment_bytes`. The final observation
    /// settles any held frame and reuses the signature checks from that
    /// read. The stream applies the second-generation capacity, caller nesting
    /// ceiling and work credits in `limits`. An incomplete or legacy read grants no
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
        SettledSelection::read(
            bytes,
            fragment_bytes,
            limits,
            signatures,
            None,
            Capture::Summary,
        )?
        .into_summary(bytes, limits)
    }
}

impl<'a> WholeSubstringRead<'a> {
    /// Read the immutable input in consecutive fragments and retain verified
    /// clear unit occurrences and the final observation's search evidence.
    ///
    /// An incomplete or legacy read grants no occurrence evidence. The stream
    /// applies the second-generation capacity, caller nesting ceiling and
    /// work credits in `limits`. Selection reuses the read's signature checks and binds to
    /// the caller's authenticated `audience` label.
    ///
    /// # Errors
    /// Returns a native forward-read or evidence allocation failure.
    pub fn read_forward(
        bytes: &'a [u8],
        fragment_bytes: NonZeroUsize,
        limits: ReadLimits,
        signatures: SignatureInputs<'_>,
        audience: &'a [u8],
    ) -> Result<Self, ReadFailure> {
        SettledSelection::read(
            bytes,
            fragment_bytes,
            limits,
            signatures,
            None,
            Capture::Substring,
        )?
        .into_substrings(bytes, limits, audience)
    }
}
