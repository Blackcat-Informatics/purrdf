// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::num::NonZeroU64;

use purrdf_hash::blake3::{Hasher, Streaming};
use purrdf_lex::cbor::{Limits, borrowed_prefix, head};

use super::{DIGEST_LENGTH, FrameEnvelope, FrameField, FrameType, WireError};

type Digest = [u8; DIGEST_LENGTH];

/// The link state under P1 §5.2.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkState {
    /// The stored identifier agrees with the identity.
    Linked,
    /// The next frame confirms the computed identifier.
    Healed,
    /// Neither link check succeeded.
    Broken,
}

/// Identifiers and shape diagnostics obtained from a frame's link check.
///
/// The caller uses the effective identifier as a predecessor when present
/// and combines the link state with later payload and content findings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct LinkCheck {
    /// The link state before any checks of the payload.
    pub state: LinkState,
    /// The exact-length identifier bytes obtained from the stored field.
    pub stored_identifier: Option<Digest>,
    /// The identifier when all identity fields have the required types.
    pub computed_identifier: Option<Digest>,
    /// The identifier this ordinary frame contributes to the chain.
    pub effective_identifier: Option<Digest>,
    /// The first ill-typed field of the identity, if any.
    pub identity_error: Option<WireError>,
    /// A wire grammar violation in the stored identifier field.
    pub identifier_error: Option<WireError>,
    /// The link state as a reader of registry version one computes it, which
    /// the framing test judges.
    pub(super) framing_state: LinkState,
}

/// P1 ordinary positions and the counted subset of P6 and P7.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FrameClass {
    Transparent,
    NoIdentifier,
    Index,
    Counted,
}

impl FrameClass {
    pub(super) const fn has_ordinary_ordinal(self) -> bool {
        matches!(self, Self::Index | Self::Counted)
    }
}

impl LinkCheck {
    pub(super) const fn frame_class(
        &self,
        transparent: bool,
        kind: Option<u64>,
        registry: NonZeroU64,
    ) -> FrameClass {
        if transparent {
            FrameClass::Transparent
        } else if self.effective_identifier.is_none() {
            FrameClass::NoIdentifier
        } else if matches!(kind, Some(code) if FrameType::code_is_closing_index(code, registry)) {
            FrameClass::Index
        } else {
            FrameClass::Counted
        }
    }
}

impl FrameEnvelope<'_> {
    /// Verify the identifier against the supplied predecessor under P1 §5,
    /// judging the content under the grammar `registry` assigns its type: a
    /// structural index of registry three or later carries its own grammar,
    /// and an ill-typed frame has no computed identifier.
    ///
    /// Supply a witness only when the immediately following item is a frame
    /// whose framing is final. An opaque item, discarded frame, or damaged
    /// region between items prevents healing.
    #[must_use]
    pub fn check_link(
        &self,
        predecessor: &Digest,
        witness: Option<&Self>,
        registry: NonZeroU64,
    ) -> LinkCheck {
        let identity_shape = self.check_identity_shape(registry);
        let identifier = self.read_field(FrameField::Identifier).fixed_bytes();
        let stored = identifier
            .as_ref()
            .ok()
            .map(|bytes| **bytes)
            .or_else(|| self.stored_identifier());
        let (state, computed) = self.link_state(
            predecessor,
            witness,
            stored,
            identity_shape.is_ok(),
            |frame| frame.check_identity_shape(registry).is_ok(),
        );
        let (framing_state, _) = self.link_state(
            predecessor,
            witness,
            stored,
            self.check_framing_identity().is_ok(),
            |frame| frame.check_framing_identity().is_ok(),
        );
        let transparent = self.transparent();
        let effective = if transparent {
            None
        } else if state == LinkState::Healed {
            computed
        } else {
            stored.or(computed)
        };
        LinkCheck {
            state,
            stored_identifier: stored,
            computed_identifier: computed,
            effective_identifier: effective,
            identity_error: identity_shape.err(),
            identifier_error: identifier.err(),
            framing_state,
        }
    }

    /// The link state and the computed identifier of this frame, where
    /// `shaped` says that its identity fields are well typed and
    /// `witness_shaped` judges the same of the following frame.
    fn link_state(
        &self,
        predecessor: &Digest,
        witness: Option<&Self>,
        stored: Option<Digest>,
        shaped: bool,
        witness_shaped: impl Fn(&Self) -> bool,
    ) -> (LinkState, Option<Digest>) {
        let computed = shaped
            .then(|| self.compute_identifier(predecessor))
            .flatten();
        let transparent = self.transparent();
        let state = if stored.is_some() && stored == computed {
            LinkState::Linked
        } else if !transparent
            && stored.is_some()
            && witness
                .zip(computed.as_ref())
                .is_some_and(|(next, computed)| {
                    witness_shaped(next)
                        && next
                            .compute_identifier(computed)
                            .is_some_and(|identifier| next.stored_identifier() == Some(identifier))
                })
        {
            LinkState::Healed
        } else {
            LinkState::Broken
        };
        (state, computed)
    }

    fn compute_identifier(&self, predecessor: &Digest) -> Option<Digest> {
        if let Some(content) = self.content_elision() {
            return content
                .identities
                .iter()
                .flatten()
                .find_map(|(before, identifier)| (before == predecessor).then_some(*identifier));
        }
        let mut hasher: Hasher = frame_hasher(predecessor);
        hasher.update(self.identity_fields());
        Some(*hasher.finalize().as_bytes())
    }
}

pub(super) fn frame_hasher<const BUFFER: usize>(predecessor: &Digest) -> Streaming<BUFFER> {
    let mut hasher = Streaming::new_derive_key("gts2 frame");
    // E(identity) starts with a seven-field record and a 32-byte digest.
    hasher.update(&[0x87, 0x58, 0x20]);
    hasher.update(predecessor);
    hasher
}

/// P1 §3.4 uses an identifier of the digest length regardless of its head.
pub(super) fn permissive_identifier(mut field: &[u8]) -> Option<Digest> {
    if let Some(bytes) = head::read_bytes(&mut field) {
        return bytes.try_into().ok();
    }
    if field.first() != Some(&0x5f) {
        return None;
    }

    // The structural envelope already delimited this byte string. Its
    // children are definite chunks, so the string and its chunks are the
    // only depth.
    let (item, _) = borrowed_prefix(field, Limits { max_depth: 2 }).ok()?;
    let mut digest = [0; DIGEST_LENGTH];
    let mut remaining = &mut digest[..];
    for chunk in item.byte_chunks()? {
        let (output, tail) = remaining.split_at_mut_checked(chunk.len())?;
        output.copy_from_slice(chunk);
        remaining = tail;
    }
    remaining.is_empty().then_some(digest)
}
