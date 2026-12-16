// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::num::NonZeroU64;

use crate::v2::link::FrameClass;
use crate::v2::{
    CommitCheck, CommitClaim, DIGEST_LENGTH, FrameEnvelope, LinkCheck, LinkState, Range, RangeFull,
};

use super::UncommittedFrameTail;

type Digest = [u8; DIGEST_LENGTH];

/// The previous frame's decision and the witness link established by healing.
#[derive(Default)]
pub(super) struct AdjacentLinks {
    pub(super) pending: Option<LinkCheck>,
    pub(super) current: Option<LinkCheck>,
}

/// The retained ordinary prefix of a segment. A pending frame contributes
/// its identifier only after its immediate witness decides its link.
#[derive(Clone, Debug)]
pub(super) struct Chain {
    head: Digest,
    registry: NonZeroU64,
    range: Range,
    pending: Option<LinkCheck>,
    committed: u64,
    frame_records: u64,
    anchored: u64,
    broken: bool,
    tail: Option<UncommittedFrameTail>,
}

impl Chain {
    pub(super) fn new(opener: Digest, registry: NonZeroU64) -> Self {
        Self {
            head: opener,
            registry,
            range: Range::new(&opener),
            pending: None,
            committed: 0,
            frame_records: 0,
            anchored: 0,
            broken: false,
            tail: None,
        }
    }

    pub(super) const fn head(&self) -> &Digest {
        &self.head
    }

    pub(super) fn next_predecessors(&self) -> super::wire::Predecessors {
        self.pending.map_or((self.head, None), |link| {
            (
                link.effective_identifier.unwrap_or(self.head),
                link.computed_identifier,
            )
        })
    }

    pub(super) const fn range(&self) -> &Range {
        &self.range
    }

    /// The ordinary position the next frame takes (P1-40a): the frames of
    /// the range after the opener, and a pending frame that holds an
    /// identifier.
    pub(super) fn next_ordinary(&self) -> u64 {
        self.range.count().get() - 1
            + u64::from(
                self.pending
                    .is_some_and(|link| link.effective_identifier.is_some()),
            )
    }

    pub(super) const fn committed(&self) -> u64 {
        self.committed
    }

    pub(super) const fn frame_records(&self) -> u64 {
        self.frame_records
    }

    pub(super) const fn anchored(&self) -> u64 {
        self.anchored
    }

    pub(super) const fn tail(&self) -> Option<UncommittedFrameTail> {
        self.tail
    }

    pub(super) fn inspect(&self, frame: &FrameEnvelope<'_>) -> LinkCheck {
        frame.check_link(&self.head, None, self.registry)
    }

    /// Keep the provisional link until an immediate witness can arrive.
    pub(super) fn hold(&mut self, link: LinkCheck) -> bool {
        if !Self::can_hold(link) {
            return false;
        }
        debug_assert!(self.pending.is_none());
        self.pending = Some(link);
        true
    }

    pub(super) fn can_hold(link: LinkCheck) -> bool {
        link.state == LinkState::Broken
            && link.effective_identifier.is_some()
            && link.computed_identifier.is_some()
            && link.stored_identifier.is_some()
    }

    /// Decide a pending link. The caller advances its frame and delivers its
    /// results before judging the witness, once the recovery run is decided.
    pub(super) fn decide(&mut self, witness: Option<&FrameEnvelope<'_>>) -> Option<LinkCheck> {
        let decided = self.preview(witness);
        self.settle(decided)
    }

    pub(super) fn settle(&mut self, decided: Option<LinkCheck>) -> Option<LinkCheck> {
        self.pending
            .take()
            .map(|pending| decided.unwrap_or(pending))
    }

    pub(super) fn preview(&self, witness: Option<&FrameEnvelope<'_>>) -> Option<LinkCheck> {
        self.preview_links(witness).pending
    }

    pub(super) fn preview_links(&self, witness: Option<&FrameEnvelope<'_>>) -> AdjacentLinks {
        let Some(mut pending) = self.pending else {
            return AdjacentLinks::default();
        };
        let current = witness
            .zip(pending.computed_identifier)
            .and_then(|(witness, computed)| {
                let link = witness.check_link(&computed, None, self.registry);
                (link.state == LinkState::Linked).then_some(link)
            });
        if current.is_some() {
            pending.state = LinkState::Healed;
            pending.effective_identifier = pending.computed_identifier;
        }
        AdjacentLinks {
            pending: Some(pending),
            current,
        }
    }

    pub(super) fn retain(
        &mut self,
        link: LinkCheck,
        commit: Option<CommitClaim<'_>>,
        position: u64,
        class: FrameClass,
    ) -> Result<Option<CommitCheck>, RangeFull> {
        let commit = commit.map(|claim| self.range.check_commit(claim, link.state));
        if let Some(identifier) = link.effective_identifier {
            self.range.append(&identifier)?;
            self.head = identifier;
        }
        // Every retained envelope has a frame record, even without an
        // ordinary ordinal. The read's item budget already admits this frame.
        self.frame_records += 1;
        if class.has_ordinary_ordinal() {
            self.broken |= link.state == LinkState::Broken;
            self.anchored += u64::from(!self.broken);
        }
        if commit.is_some_and(|check| check.valid) {
            // The range includes the opener and the valid commit.
            self.committed = self.range.count().get() - 1;
            self.tail = None;
        } else if class == FrameClass::Counted {
            self.tail
                .get_or_insert(UncommittedFrameTail { position, count: 0 })
                .count += 1;
        }
        Ok(commit)
    }
}

#[cfg(test)]
mod tests {
    use core::num::NonZeroU64;

    use crate::v2::{FrameField, Header, Item};

    use super::{Chain, FrameClass, LinkState};

    #[test]
    fn a_pending_frame_cannot_advance_the_prefix_before_its_witness() {
        let bytes = include_bytes!("../../../tests/fixtures/v2/P1/link-healed-effective.bin");
        let opener = Item::first(bytes).unwrap().unwrap();
        assert_eq!(
            Header::decode(opener).unwrap().registry_version(),
            NonZeroU64::MIN
        );
        let opener_id = Header::decode(opener).unwrap().identifier().unwrap();
        let items = &bytes[opener.bytes().len()..];
        let pending = Item::first(items).unwrap().unwrap();
        let witness = Item::first(&items[pending.bytes().len()..])
            .unwrap()
            .unwrap();
        let pending = pending.frame().unwrap().unwrap();
        let witness = witness.frame().unwrap().unwrap();

        let mut chain = Chain::new(
            opener_id,
            Header::decode(opener).unwrap().registry_version(),
        );
        let provisional = chain.inspect(&pending);
        assert_eq!(provisional.state, LinkState::Broken);
        assert!(chain.hold(provisional));
        assert_eq!(chain.head(), &opener_id);
        assert_eq!(chain.range().count().get(), 1);
        assert_eq!(chain.committed(), 0);
        let decided = chain.decide(Some(&witness)).unwrap();
        assert_eq!(decided.state, LinkState::Healed);
        assert_eq!(
            decided.effective_identifier,
            provisional.computed_identifier
        );
        chain.retain(decided, None, 1, FrameClass::Counted).unwrap();
        assert_eq!(chain.range().count().get(), 2);
        let after = chain.inspect(&witness);
        assert_eq!(after.state, LinkState::Linked);
        assert_eq!(
            witness.read_field(FrameField::Identifier).bytes().unwrap(),
            after.effective_identifier.as_ref().unwrap().as_slice(),
        );
    }
}
