// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use super::{GraphReader, Segment};
use crate::v2::{
    ContentError, FrameEnvelope, FrameField, PayloadOutcome, PayloadUnchecked, ReadFailure,
    SegmentFrame,
    fields::Fields,
    sealing::{InnerKind, NO_KEYS, OpenedInner, SealError},
};

/// An ordinary index and any named states after it are conditional until the segment's first seal or end.
pub(super) struct ClearIndexes {
    canonical_header: Option<usize>,
    pub(super) sealed: bool,
    first_wire: Option<usize>,
    admitted: u64,
    pub(super) awaiting_states: Vec<([u8; 32], crate::v2::references::NamedState)>,
}

impl ClearIndexes {
    pub(super) const fn new(canonical_header: Option<usize>) -> Self {
        Self {
            canonical_header,
            sealed: false,
            first_wire: None,
            admitted: 0,
            awaiting_states: Vec::new(),
        }
    }

    pub(super) fn observe_index(&mut self, wire: usize, admitted: bool) {
        self.first_wire.get_or_insert(wire);
        self.admitted += u64::from(admitted);
    }

    pub(super) const fn has_pending_index(&self) -> bool {
        self.first_wire.is_some() && !self.sealed
    }

    pub(super) fn publish_states(
        &mut self,
        states: &mut crate::v2::references::StateCatalog,
        admitted: bool,
    ) -> Result<(), ReadFailure> {
        for (id, state) in std::mem::take(&mut self.awaiting_states) {
            states
                .record_commit(id, admitted.then_some(state))
                .map_err(ReadFailure::Fold)?;
        }
        Ok(())
    }
}

// Capture the verified blob index and key of direct sealed members for
// private delivery. Neither a recipe nor a clear copy is sufficient.
#[derive(Default)]
pub(in crate::v2) struct PrivateMembers(pub(in crate::v2) Vec<(usize, [u8; 32])>);
purrdf_hash::debug_non_exhaustive!(PrivateMembers {});

impl<'a> GraphReader<'a, '_> {
    pub(super) fn begin_sealed_layout(
        &mut self,
        segment: &mut Segment<'a>,
    ) -> Result<(), ReadFailure> {
        use crate::v2::{FrameType, ReadError, fields::push, sealing::FORBIDDEN_INDEX};
        let layout = &mut segment.seal_layout;
        if layout.sealed {
            return Ok(());
        }
        layout.sealed = true;
        if let Some(offset) = layout.canonical_header {
            push(
                &mut self.graph.sealed_canonical_headers,
                (segment.file_ordinal, offset),
            )?;
        }
        let Some(start) = layout.first_wire.take() else {
            return Ok(());
        };
        let first_offset = self.graph.frame_wire[start].offset;
        let mut ordinary_index = false;
        for (frame, ordinary) in self.graph.frame_wire[start..]
            .iter_mut()
            .zip(&mut self.graph.ordinary_folds[start..])
        {
            if frame
                .frame_type
                .is_some_and(|code| FrameType::code_is_closing_index(code, segment.registry))
            {
                frame.record_opaque(crate::v2::forward::OpaqueReason::Malformed);
                if let Some(fold) = ordinary {
                    *fold = false;
                    ordinary_index = true;
                }
                push(
                    &mut self.graph.frame_failures,
                    ReadError {
                        offset: frame.offset,
                        failure: FORBIDDEN_INDEX.into(),
                    },
                )?;
            }
        }
        self.graph.left_out += layout.admitted;
        self.graph.index_checks.truncate(
            self.graph
                .index_checks
                .partition_point(|f| f.offset < first_offset),
        );
        if ordinary_index {
            segment.state_run = None;
        }
        layout.publish_states(&mut self.graph.state_source.commits, !ordinary_index)
    }

    pub(super) fn settle_keys(
        &mut self,
        segment: &mut Segment<'a>,
        next: Option<(u64, u64)>,
    ) -> Result<(), ReadFailure> {
        let Some(pending) = segment.pending_keys.take() else {
            return Ok(());
        };
        if !segment.keys.settle(pending.key, next)? {
            self.graph.ordinary_folds[pending.wire] = Some(false);
            self.graph.left_out += 1;
            self.graph.retain_content_failure(
                pending.offset,
                ReadFailure::Wire(crate::v2::sealing::KEY_LAYOUT_ERROR),
            )?;
            segment.state_run = None;
        }
        Ok(())
    }

    pub(super) fn observe_sealed(
        &mut self,
        frame: FrameEnvelope<'a>,
        outer: SegmentFrame<'a>,
        offset: usize,
        ordinal: u64,
        authenticates: bool,
        segment: &mut Segment<'a>,
    ) -> Result<(), ReadFailure> {
        let body = frame.read_field(FrameField::Payload).bytes()?;
        let result = self
            .failures
            .open(
                &mut segment.keys,
                self.sealing.unwrap_or(&NO_KEYS),
                &segment.header_identifier,
                ordinal,
                &frame,
                body,
                Some(&mut self.cryptographic),
            )
            .and_then(|(key, plain)| {
                let mut opened = OpenedInner::decode(
                    plain.as_slice(),
                    segment.registry,
                    &mut self.payload,
                    |kind| {
                        segment.members.opened(key, kind);
                    },
                )?;
                let kind = opened.kind;
                let before = self.graph.left_out;
                let content = Fields::new(opened.content);
                match kind {
                    InnerKind::Terms
                    | InnerKind::Quads
                    | InnerKind::ReifierBindings
                    | InnerKind::Annotations
                    | InnerKind::EmptyGraphs => {
                        let frame_type = kind.frame().ok_or(ReadFailure::MissingContent)?;
                        let mut checked = segment
                            .verifier
                            .admit_inner(
                                outer,
                                frame_type,
                                content,
                                std::mem::take(&mut opened.payload),
                            )
                            .map_err(ReadFailure::Segment)?;
                        if kind == InnerKind::Terms {
                            self.observe_terms_frame(&mut checked, offset, segment, ordinal, true)?;
                        } else {
                            self.observe_rows(checked, None, (offset, ordinal), segment)?;
                        }
                    }
                    InnerKind::Bindings | InnerKind::Suppress => {
                        self.observe_reference_frame(
                            kind.frame().ok_or(ReadFailure::MissingContent)?,
                            content,
                            &opened.payload,
                            offset,
                            segment,
                        )?;
                        if kind == InnerKind::Suppress {
                            segment
                                .authentication
                                .count_folded_suppression(authenticates);
                        }
                    }
                    InnerKind::Pack | InnerKind::External => {
                        segment.opening_pack = (kind == InnerKind::Pack).then_some(key);
                        let result = self.opened_blob(
                            kind.frame().ok_or(ReadFailure::MissingContent)?,
                            content,
                            &opened.payload,
                            (offset, ordinal),
                            segment,
                        );
                        segment.opening_pack = None;
                        result?;
                    }
                    // P8-66: admitted, folded and contributing nothing; the
                    // pair, role and body were judged when the record opened.
                    InnerKind::Snapshot => {}
                    InnerKind::Members => {
                        segment
                            .members
                            .check(key, ordinal, content, &opened.payload)?;
                    }
                }
                if self.graph.left_out == before {
                    self.visibility.folded_seal(kind == InnerKind::Suppress);
                }
                Ok(())
            });
        if let Err(failure) = result {
            let outcome = match &failure {
                ReadFailure::Seal(SealError::Aead | SealError::Commitment)
                | ReadFailure::PayloadDamage(_) => Some(PayloadOutcome::Damaged),
                ReadFailure::PayloadRefusal(refusal) if refusal.is_unknown_codec() => {
                    Some(PayloadOutcome::Unchecked(PayloadUnchecked::UnknownCodec))
                }
                ReadFailure::PayloadRefusal(_) => {
                    Some(PayloadOutcome::Unchecked(PayloadUnchecked::ExceedsCapacity))
                }
                ReadFailure::Wire(error)
                    if error.reason == crate::v2::MalformedReason::CodecConstraint =>
                {
                    Some(PayloadOutcome::Damaged)
                }
                ReadFailure::SegmentKeyUnavailable
                | ReadFailure::FailedOpenings
                | ReadFailure::Wire(_)
                | ReadFailure::Content(ContentError::Malformed(_)) => None,
                ReadFailure::UnknownFrame(_)
                | ReadFailure::Content(ContentError::UnknownEnumeration { .. }) => {
                    segment.verifier.stop_content();
                    None
                }
                _ => return Err(failure),
            };
            if let Some(outcome) = outcome {
                let wire = self
                    .graph
                    .frame_wire
                    .last_mut()
                    .ok_or(ReadFailure::MissingContent)?;
                wire.payload = outcome;
            }
            self.graph.left_out += 1;
            self.graph.note_content_omission(offset);
            if matches!(failure, ReadFailure::SegmentKeyUnavailable) {
                self.graph.record_fold_failure(offset, &failure);
            } else {
                self.graph.retain_content_failure(offset, failure)?;
            }
        }
        Ok(())
    }
}
