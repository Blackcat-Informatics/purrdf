// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P8 recipient key material, segment key wrapping and sealed content.

mod cipher;
pub(super) use cipher::hmac;
#[cfg(test)]
pub(super) use cipher::qualification;
mod inner;
#[cfg(test)]
pub(super) use inner::tests::plain;
mod keys;
mod member_layout;
mod members;
mod open;
mod table;
mod wrap;
#[cfg(test)]
pub(super) use wrap::wrap_known_answer;
mod xwing;

pub use cipher::{SealAddress, SealError, SealedPayload, SegmentKey};
pub use inner::{InnerFrame, InnerKind, OpenedInner};
pub use wrap::{WrapError, WrappedKey};
pub use xwing::{RecipientInputError, RecipientKeyError, RecipientPublicKey, RecipientSecretKey};

pub use keys::{InputError, InputRefusal, RecipientInput, SealingInputs, SegmentInput};
pub(in crate::v2) use member_layout::MemberLayout;
pub use members::MemberFinding;
pub(in crate::v2) use members::{MEMBERS_PER_RUN, MemberHistory};
pub(in crate::v2) use open::{NO_KEYS, OpeningCounts, envelope_index};
pub use table::{KeyFinding, KeyFindingReason};
pub(in crate::v2) use table::{KeyTable, PendingKey, TableError};

/// P8-22 includes the 16-byte authentication tag in the ciphertext length.
pub(in crate::v2) const CIPHERTEXT_LENGTH: core::ops::RangeInclusive<u64> = 17..=(1 << 27) + 16;

pub(in crate::v2) const KEY_LAYOUT_ERROR: crate::v2::WireError =
    crate::v2::WireError::new(crate::v2::MalformedReason::UnorderedOrRepeated, 0);

/// P8-28 forbids clear index frames in a segment containing keys or seals.
pub(in crate::v2) const FORBIDDEN_INDEX: crate::v2::WireError =
    crate::v2::WireError::new(crate::v2::MalformedReason::ForbiddenCombination, 0);
