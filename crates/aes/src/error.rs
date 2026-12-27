// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The refusals of both ciphers.

use core::fmt;

/// Why a seal or an opening was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// The plaintext or the associated data exceeds the mode's bound.
    Length,
    /// The tag does not authenticate the nonce, the associated data and the
    /// ciphertext under this key.
    Authentication,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Length => "the plaintext or associated data exceeds the cipher's length bound",
            Self::Authentication => "the authentication tag does not match",
        })
    }
}

impl std::error::Error for Error {}

impl thin_rust_error::StructuredError for Error {
    thin_rust_error::error_visit! {
        Length => "aes-length" {},
        Authentication => "aes-authentication" {},
    }
}
