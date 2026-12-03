// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use crate::v2::forward::PayloadVerdict;
use crate::v2::{
    FrameCheck, LinkState, PayloadRefusal, PayloadState, StoredState, UnknownFrameType, WireError,
};

/// Independent wire findings for one frame in a whole read.
///
/// The record is absent for frames without these findings. A frame may have
/// multiple findings, regardless of which one determines its fold state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct FrameWireFindings {
    /// File-relative segment ordinal.
    pub segment: u64,
    /// Item position within the segment.
    pub position: usize,
    /// First envelope grammar error when one was found.
    pub malformed: Option<WireError>,
    /// Type or criticality of a frame whose type the reader does not hold.
    pub unknown_type: Option<UnknownFrameType>,
    /// Payload damage or refusal, independent of grammar and link findings.
    pub payload: Option<PayloadVerdict>,
}

impl FrameWireFindings {
    pub(super) const fn from_check(
        segment: u64,
        position: usize,
        check: &FrameCheck<'_>,
    ) -> Option<Self> {
        let payload = match check.payload.state {
            PayloadState::Verified(_) => None,
            _ => Some(PayloadVerdict::read(&check.payload.state)),
        };
        if check.malformed.is_none() && check.unknown_type.is_none() && payload.is_none() {
            return None;
        }
        Some(Self {
            segment,
            position,
            malformed: check.malformed,
            unknown_type: check.unknown_type,
            payload,
        })
    }
}

/// The independently checked envelope of a retained generation 2 frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct FrameWireResult {
    pub(in crate::v2) class: crate::v2::link::FrameClass,
    pub(in crate::v2) detached: bool,
    pub(in crate::v2) malformed: bool,
    /// File-relative segment ordinal.
    pub segment: u64,
    /// Item position within the segment, with its opener at zero.
    pub position: usize,
    /// File-relative byte offset.
    pub offset: usize,
    /// Length of the original encoded frame in bytes.
    pub length: usize,
    /// Deterministic frame type code as read, including unknown codes.
    pub frame_type: Option<u64>,
    /// Decoded payload length when the field is a deterministic unsigned integer.
    pub decoded_length: Option<u64>,
    /// Encoded length of the content element, including its CBOR head.
    pub content_length: u64,
    /// Encoded length of the stored payload element, including its CBOR head.
    pub payload_length: u64,
    /// Encoded length of the signatures element, including its CBOR head.
    pub signatures_length: u64,
    pub(in crate::v2) profile: FrameProfileFacts,
    /// Link verdict, after checking a final witness where applicable.
    pub link: LinkState,
    /// The payload verdict without retaining the decoded bytes.
    pub payload: PayloadOutcome,
    /// Verdict of the stored check when the storage form provides one.
    pub stored: Option<StoredState>,
}

/// Already-checked frame facts needed only by declared profile policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::v2) struct FrameProfileFacts {
    /// Whether this frame is a valid P5 commit.
    pub(in crate::v2) valid_commit: bool,
    /// Whether the signatures element has the P6 record grammar.
    pub(in crate::v2) signatures_valid: bool,
}

/// The payload outcome recorded separately from the link and stored checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PayloadOutcome {
    /// The payload satisfies the length and digest checks.
    Verified,
    /// A grammar, decoding, length or digest check failed.
    Damaged,
    /// The reader could not check the payload.
    Unchecked(PayloadUnchecked),
}

/// The two causes of an unchecked payload in the typed result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PayloadUnchecked {
    /// The reader does not implement the codec or storage form.
    UnknownCodec,
    /// A stored or decoded byte capacity refused the payload check.
    ExceedsCapacity,
}

impl From<&PayloadState<'_>> for PayloadOutcome {
    fn from(state: &PayloadState<'_>) -> Self {
        match state {
            PayloadState::Verified(_) => Self::Verified,
            PayloadState::Damaged(_) => Self::Damaged,
            PayloadState::Unchecked(
                PayloadRefusal::UnknownCodec(_) | PayloadRefusal::UnknownStorage(_),
            ) => Self::Unchecked(PayloadUnchecked::UnknownCodec),
            PayloadState::Unchecked(
                PayloadRefusal::StoredSize(_)
                | PayloadRefusal::DecodedSize(_)
                | PayloadRefusal::TotalDecoded(_),
            ) => Self::Unchecked(PayloadUnchecked::ExceedsCapacity),
        }
    }
}
