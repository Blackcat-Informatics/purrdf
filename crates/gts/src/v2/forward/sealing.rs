// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P8 frame admission shared by live arrivals and temporary stream results.

use super::content::Input;
use super::result::{
    ContentFinding, FrameFindings, FrameFold, FrameFoldResult, OpaqueReason, PayloadVerdict,
};
use crate::v2::read::Credit;
use crate::v2::{
    FrameEnvelope, FrameField, FrameType, MalformedReason, PayloadBudget, PayloadRefusal,
    ReadFailure, UnknownFrameType,
    fields::Fields,
    sealing::{
        InnerKind, KeyTable, MemberLayout, OpenedInner, OpeningCounts, PendingKey, SealError,
        SealingInputs, TableError, envelope_index,
    },
};
use std::{collections::TryReserveError, num::NonZeroU64};

#[derive(Debug)]
pub(super) struct Seals<'a> {
    canonical_header: Option<(u64, u64)>,
    seen_index: bool,
    admitted_indexes: u64,
    sealed: bool,
    table: KeyTable<'a>,
    members: MemberLayout,
    pending: Option<(PendingKey<'a>, FrameFoldResult, Option<[u8; 32]>)>,
    /// A keys frame whose layout is decided and whose result waits for its
    /// events.
    ready: Option<KeyRecord>,
}

/// The result of a keys frame whose layout is decided.
#[derive(Debug)]
pub(super) struct KeyRecord {
    pub(super) result: FrameFoldResult,
    pub(super) identifier: Option<[u8; 32]>,
    /// The frames the layout left out: one for a layout failure.
    pub(super) omitted: u64,
}

/// A cryptographic or per-key refusal while opening a sealed frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SealFinding {
    /// The ciphertext failed AEAD authentication.
    Aead,
    /// The complete synthetic value disagreed.
    Commitment,
    /// The read reached the maximum failed openings under this key.
    FailedOpenings,
}

/// Sealing evidence which can affect an earlier item in the same segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SealNotice {
    /// Findings at one key declaration or its first sealed envelope. A missing-key count replaces its earlier count.
    Key {
        /// File-relative segment ordinal.
        segment: u64,
        /// Recipient entry index or resolution at the original item position.
        finding: crate::v2::sealing::KeyFinding,
    },
    /// The first keys or sealed envelope excludes all clear indexes in this segment.
    /// Earlier indexes become opaque with `forbidden_combination`; discard their index claims.
    ClearIndexLayout {
        /// File-relative segment ordinal.
        segment: u64,
        /// Byte offset and length of a readable opener with a forbidden canonical claim.
        canonical_header: Option<(u64, u64)>,
        /// At least one clear index was seen before the sealing envelope.
        earlier_indexes: bool,
    },
}

impl SealNotice {
    pub(in crate::v2) fn key(self) -> (u64, u64, u8, u64) {
        use crate::v2::sealing::KeyFindingReason as Reason;
        match self {
            Self::ClearIndexLayout { segment, .. } => (segment, 0, 0, 0),
            Self::Key { segment, finding } => {
                let (kind, index) = match finding.reason {
                    Reason::Recipient { index, .. } => (1, index),
                    Reason::UnwrapFailed { index } => (2, index),
                    Reason::KeyConflict => (3, 0),
                    Reason::SegmentKeyNotHeld { .. } => (4, 0),
                };
                (segment, finding.position, kind, index)
            }
        }
    }
    pub(in crate::v2) fn count(self) -> u64 {
        if let Self::Key {
            finding:
                crate::v2::sealing::KeyFinding {
                    reason: crate::v2::sealing::KeyFindingReason::SegmentKeyNotHeld { count },
                    ..
                },
            ..
        } = self
        {
            count
        } else {
            0
        }
    }
}

impl<'a> Seals<'a> {
    pub(super) fn new(canonical_header: Option<(u64, u64)>) -> Self {
        Self {
            canonical_header,
            seen_index: false,
            admitted_indexes: 0,
            sealed: false,
            table: KeyTable::incremental(),
            members: MemberLayout::default(),
            pending: None,
            ready: None,
        }
    }
    pub(super) fn layout(
        &mut self,
        registry: NonZeroU64,
        segment: u64,
        kind: Option<FrameType>,
        emit: impl FnOnce(SealNotice),
    ) -> u64 {
        if registry.get() < 2
            || self.sealed
            || !matches!(kind, Some(FrameType::Keys | FrameType::Sealed))
        {
            return 0;
        }
        self.sealed = true;
        if self.canonical_header.is_some() || self.seen_index {
            emit(SealNotice::ClearIndexLayout {
                segment,
                canonical_header: self.canonical_header,
                earlier_indexes: self.seen_index,
            });
        }
        self.admitted_indexes
    }
    pub(super) const fn forbids(&self, kind: Option<FrameType>) -> bool {
        self.sealed && matches!(kind, Some(FrameType::Index))
    }
    pub(super) fn index_fold(&mut self, kind: Option<FrameType>, fold: FrameFold) {
        if !self.sealed && kind == Some(FrameType::Index) {
            self.seen_index = true;
            self.admitted_indexes += u64::from(fold == FrameFold::NotContent);
        }
    }
    pub(super) fn emit_findings(&mut self, segment: u64, mut emit: impl FnMut(SealNotice)) {
        for finding in self
            .table
            .take_findings()
            .into_iter()
            .chain(self.table.missing_update())
        {
            emit(SealNotice::Key { segment, finding });
        }
    }

    /// Whether a keys frame waits for the layout of the next envelope.
    pub(super) const fn waits(&self) -> bool {
        self.pending.is_some() || self.ready.is_some()
    }

    pub(super) fn snapshot(&self) -> Result<Seals<'_>, TryReserveError> {
        Ok(Seals {
            canonical_header: self.canonical_header,
            seen_index: self.seen_index,
            admitted_indexes: self.admitted_indexes,
            sealed: self.sealed,
            table: self.table.snapshot()?,
            members: self.members.snapshot()?,
            pending: self
                .pending
                .as_ref()
                .map(|(key, frame, id)| {
                    Ok::<_, TryReserveError>((key.snapshot(), frame.try_clone()?, *id))
                })
                .transpose()?,
            ready: None,
        })
    }

    pub(super) fn project_pending(&self) -> Result<Option<FrameFoldResult>, ReadFailure> {
        self.pending
            .as_ref()
            .map(|(_, f, _)| {
                let mut result = f.try_clone()?;
                mark_layout_failure(&mut result);
                Ok(result)
            })
            .transpose()
    }

    pub(super) fn wait(
        &mut self,
        key: PendingKey<'a>,
        frame: FrameFoldResult,
        id: Option<[u8; 32]>,
    ) {
        self.pending = Some((key, frame, id));
    }

    pub(super) fn before(
        &mut self,
        registry: NonZeroU64,
        frame: Option<&FrameEnvelope<'_>>,
        position: u64,
        emit: &mut impl FnMut(FrameFoldResult, Option<[u8; 32]>),
    ) -> Result<u64, ReadFailure> {
        Ok(self
            .settle_state(registry, frame, position)?
            .map_or(0, |record| {
                emit(record.result, record.identifier);
                record.omitted
            }))
    }

    /// Decide the layout of the keys frame that waits for the next envelope,
    /// without delivering its result. A transparent frame decides nothing.
    ///
    /// # Errors
    /// An allocation refusal of the key table.
    pub(super) fn settle_state(
        &mut self,
        registry: NonZeroU64,
        frame: Option<&FrameEnvelope<'_>>,
        position: u64,
    ) -> Result<Option<KeyRecord>, ReadFailure> {
        if frame.is_some_and(FrameEnvelope::transparent) {
            return Ok(None);
        }
        if let Some(record) = self.ready.take() {
            return Ok(Some(record));
        }
        let index = frame
            .filter(|_| registry.get() >= 2)
            .and_then(envelope_index);
        let Some((pending, mut result, identifier)) = self.pending.take() else {
            return Ok(None);
        };
        let holds = self
            .table
            .settle(pending, index.map(|index| (index, position)))?;
        if !holds {
            mark_layout_failure(&mut result);
        }
        let omitted = u64::from(!holds);
        Ok(Some(KeyRecord {
            result,
            identifier,
            omitted,
        }))
    }

    /// Decide the layout of a keys frame the stream has not yet delivered
    /// with the envelope that follows it: its key joins the table before the
    /// following frame opens. Returns whether the layout holds.
    ///
    /// # Errors
    /// An allocation refusal of the key table.
    pub(super) fn settle_prepared(
        &mut self,
        key: PendingKey<'a>,
        registry: NonZeroU64,
        frame: &FrameEnvelope<'_>,
        position: u64,
    ) -> Result<bool, ReadFailure> {
        let index = (registry.get() >= 2)
            .then(|| envelope_index(frame))
            .flatten();
        Ok(self
            .table
            .settle(key, index.map(|index| (index, position)))?)
    }

    /// Hold the result of a keys frame whose layout [`Self::settle_prepared`]
    /// decided.
    pub(super) fn ready(
        &mut self,
        holds: bool,
        mut result: FrameFoldResult,
        identifier: Option<[u8; 32]>,
    ) {
        if !holds {
            mark_layout_failure(&mut result);
        }
        self.ready = Some(KeyRecord {
            result,
            identifier,
            omitted: u64::from(!holds),
        });
    }

    /// Take the notices the key table queued.
    ///
    /// # Errors
    /// An allocation refusal.
    pub(super) fn drain_findings(&mut self, segment: u64) -> Result<Vec<SealNotice>, ReadFailure> {
        let mut notices = Vec::new();
        for finding in self
            .table
            .take_findings()
            .into_iter()
            .chain(self.table.missing_update())
        {
            notices.try_reserve(1).map_err(ReadFailure::from)?;
            notices.push(SealNotice::Key { segment, finding });
        }
        Ok(notices)
    }

    pub(super) fn prepare(
        &self,
        position: u64,
        registry: NonZeroU64,
        frame: &FrameEnvelope<'_>,
        bytes: &[u8],
        inputs: &SealingInputs,
    ) -> Result<PendingKey<'static>, ReadFailure> {
        self.table
            .prepare(
                position,
                registry,
                frame.field(FrameField::Content),
                frame.field(FrameField::Storage) == [0x81, 1],
                bytes,
                inputs,
            )
            .map_err(|e| match e {
                TableError::Wire(e) => ReadFailure::Wire(e),
                TableError::Allocation(e) => e.into(),
            })
    }

    /// Resolve the key of a sealed frame and decrypt its body: the key
    /// resolution debits tag 1 and the opening tag 2 from `credit`, after the
    /// checks that make each eligible and before it runs. The stream calls
    /// this at the item boundary that decides the frame, before it delivers
    /// any event of the frame, and decodes the plaintext with [`Self::inspect`].
    ///
    /// # Errors
    /// A refusal of the frame that [`refusal`] places, or the stop of a failed
    /// debit or an observed signal.
    pub(super) fn unseal(
        &mut self,
        frame: &FrameEnvelope<'_>,
        body: &[u8],
        scope: &mut Scope<'_>,
        credit: &mut Credit<'_>,
    ) -> Result<Unsealed, ReadFailure> {
        let (key, plain) = scope.failures.open(
            &mut self.table,
            scope.inputs,
            scope.opener,
            scope.ordinal,
            frame,
            body,
            Some(credit),
        )?;
        Ok(Unsealed { key, plain })
    }

    /// Decode the plaintext of a frame [`Self::unseal`] opened and pass a
    /// frame inside it to `inspect`.
    pub(super) fn inspect<T>(
        &mut self,
        Unsealed { key, plain }: Unsealed,
        scope: &mut Scope<'_>,
        inspect: impl FnOnce(Input<'_>) -> Result<(T, u64), ReadFailure>,
    ) -> Result<(InnerKind, Option<T>), ReadFailure> {
        let opened = OpenedInner::decode(&plain, scope.registry, scope.budget, |kind| {
            self.members.opened(kind);
        })?;
        let content = Fields::new(opened.content);
        if let Some(kind) = opened.kind.frame() {
            let (result, count) = inspect(Input {
                kind,
                content,
                bytes: &opened.payload,
            })?;
            if kind == FrameType::Pack {
                self.members.pack_count(count);
            }
            Ok((opened.kind, Some(result)))
        } else {
            self.members
                .check(key, scope.ordinal, content, &opened.payload)?;
            Ok((opened.kind, None))
        }
    }

    /// Record the key a sealed envelope uses, before the frame opens.
    pub(super) fn observe_envelope(
        &mut self,
        frame: &FrameEnvelope<'_>,
        registry: NonZeroU64,
    ) -> Result<(), ReadFailure> {
        if registry.get() >= 2
            && let Some(key) = envelope_index(frame)
        {
            self.table.observe_seal(key)?;
        }
        Ok(())
    }

    /// Place an envelope in the member layout once every earlier frame has
    /// folded.
    pub(super) fn place_envelope(
        &mut self,
        frame: &FrameEnvelope<'_>,
        registry: NonZeroU64,
        ordinal: Option<u64>,
    ) -> Result<(), ReadFailure> {
        if registry.get() >= 2 && !frame.transparent() {
            self.members.envelope(
                ordinal,
                frame.read_field(FrameField::FrameType).uint().ok()
                    == Some(FrameType::Sealed as u64),
                envelope_index(frame),
                self.table.len(),
            )?;
        }
        Ok(())
    }

    pub(super) fn note_envelope(
        &mut self,
        frame: &FrameEnvelope<'_>,
        registry: NonZeroU64,
        ordinal: Option<u64>,
    ) -> Result<(), ReadFailure> {
        self.observe_envelope(frame, registry)?;
        self.place_envelope(frame, registry, ordinal)
    }
}

/// The key index and plaintext of a sealed frame that opened.
#[derive(Debug)]
pub(super) struct Unsealed {
    key: u64,
    plain: Vec<u8>,
}

impl Unsealed {
    /// The authenticated plaintext.
    pub(super) fn plain(&self) -> &[u8] {
        &self.plain
    }

    /// A copy of the key index and plaintext.
    ///
    /// # Errors
    /// The allocation refusal of the copy.
    pub(super) fn duplicate(&self) -> Result<Self, TryReserveError> {
        Ok(Self {
            key: self.key,
            plain: crate::v2::fields::copy_bytes(&self.plain)?,
        })
    }
}

pub(super) struct Scope<'a> {
    pub(super) inputs: &'a SealingInputs,
    pub(super) failures: &'a mut OpeningCounts,
    pub(super) budget: &'a mut PayloadBudget,
    pub(super) registry: NonZeroU64,
    pub(super) opener: &'a [u8; 32],
    pub(super) ordinal: u64,
}

fn mark_layout_failure(result: &mut FrameFoldResult) {
    result.state = FrameFold::Opaque(OpaqueReason::Malformed);
    result
        .findings
        .mark_sealing_wire(crate::v2::sealing::KEY_LAYOUT_ERROR);
}

pub(super) fn refusal(
    failure: ReadFailure,
    findings: &mut FrameFindings,
    verdict: &mut PayloadVerdict,
) -> Result<FrameFold, ReadFailure> {
    let reason = match failure {
        ReadFailure::SegmentKeyUnavailable => OpaqueReason::MissingKey,
        ReadFailure::FailedOpenings => {
            findings.sealing = Some(SealFinding::FailedOpenings);
            OpaqueReason::ExceedsCapacity
        }
        ReadFailure::Seal(e @ (SealError::Aead | SealError::Commitment)) => {
            findings.sealing = Some(if matches!(e, SealError::Aead) {
                SealFinding::Aead
            } else {
                SealFinding::Commitment
            });
            *verdict = PayloadVerdict::SealFailed;
            OpaqueReason::Damaged
        }
        ReadFailure::PayloadDamage(e) => {
            findings.inner_payload = true;
            *verdict = PayloadVerdict::damaged(&e);
            OpaqueReason::Damaged
        }
        ReadFailure::PayloadRefusal(cause) => {
            findings.inner_payload = true;
            *verdict = PayloadVerdict::Unchecked(cause);
            if matches!(
                cause,
                PayloadRefusal::UnknownCodec(_) | PayloadRefusal::UnknownStorage(_)
            ) {
                OpaqueReason::UnknownCodec
            } else {
                OpaqueReason::ExceedsCapacity
            }
        }
        ReadFailure::Wire(cause) => {
            if cause.reason == MalformedReason::CodecConstraint {
                *verdict = PayloadVerdict::Malformed;
            }
            findings.mark_sealing_wire(cause);
            OpaqueReason::Malformed
        }
        ReadFailure::UnknownFrame(kind) => {
            findings.content = Some(ContentFinding::Unknown { kind, offset: 0 });
            OpaqueReason::UnsupportedCritical
        }
        other => {
            let mut finding = ContentFinding::read(other, true)?;
            if let ContentFinding::Unknown { kind, .. } = &mut finding {
                *kind = UnknownFrameType::Critical(FrameType::Sealed as u64);
            }
            findings.content = Some(finding);
            finding.reason()
        }
    };
    Ok(FrameFold::Opaque(reason))
}
