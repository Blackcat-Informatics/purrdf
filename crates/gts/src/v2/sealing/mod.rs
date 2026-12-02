// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P8 recipient key material, segment key wrapping and sealed content.

mod cipher;
mod inner;
mod wrap;
mod xwing;

pub use cipher::{SealAddress, SealError, SealedPayload, SegmentKey};
pub use inner::{InnerFrame, InnerKind, OpenedInner};
pub use wrap::{WrapError, WrappedKey};
pub use xwing::{RecipientKeyError, RecipientPublicKey, RecipientSecretKey};
