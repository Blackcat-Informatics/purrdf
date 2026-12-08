// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! AES-256-GCM-SIV (RFC 8452) with a 96-bit nonce and a 128-bit tag.

use core::fmt;

use purrdf_ed25519::constant_time_eq;

use crate::backend::{Backend, BackendUnavailable};
use crate::engine::Keys;
use crate::error::Error;
use crate::{KEY_LEN, NONCE_LEN, TAG_LEN};

/// AES-256-GCM-SIV under one key-generating key.
///
/// Each nonce derives its own message-authentication and message-encryption
/// keys (RFC 8452 section 4), so a repeated nonce discloses only whether the
/// same plaintext and associated data were sealed twice. Misuse resistance
/// covers accidental nonce reuse; it is not a license to reuse nonces on
/// purpose (RFC 8452 section 9), so callers still choose each nonce to be
/// unique.
pub struct Aes256GcmSiv {
    master: Keys,
}

impl fmt::Debug for Aes256GcmSiv {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Aes256GcmSiv").finish_non_exhaustive()
    }
}

impl Aes256GcmSiv {
    /// The longest plaintext in bytes: `2^36` (RFC 8452 section 6).
    pub const P_MAX: u64 = 1 << 36;
    /// The longest associated data in bytes: `2^36` (RFC 8452 section 6).
    pub const A_MAX: u64 = 1 << 36;

    /// A cipher on the path [`Backend::selected`] names.
    #[must_use]
    pub fn new(key: &[u8; KEY_LEN]) -> Self {
        let engine = Backend::selected()
            .engine()
            .expect("the selected path is available by construction");
        Self {
            master: Keys::new(engine, key),
        }
    }

    /// A cipher pinned to `backend`.
    ///
    /// # Errors
    /// [`BackendUnavailable`] when this processor cannot run the path.
    pub fn with_backend(key: &[u8; KEY_LEN], backend: Backend) -> Result<Self, BackendUnavailable> {
        backend
            .engine()
            .map(|engine| Self {
                master: Keys::new(engine, key),
            })
            .ok_or(BackendUnavailable(backend))
    }

    /// Encrypts `buffer` in place and returns the tag.
    ///
    /// # Errors
    /// [`Error::Length`] when `buffer` exceeds [`Self::P_MAX`] or `aad`
    /// exceeds [`Self::A_MAX`].
    pub fn encrypt_in_place_detached(
        &self,
        nonce: &[u8; NONCE_LEN],
        aad: &[u8],
        buffer: &mut [u8],
    ) -> Result<[u8; TAG_LEN], Error> {
        check_lengths(aad.len() as u64, buffer.len() as u64)?;
        let mut tag = [0u8; TAG_LEN];
        self.master
            .siv_message::<true>((nonce, aad), buffer, &mut tag);
        Ok(tag)
    }

    /// Decrypts `buffer` in place and checks it against `tag`.
    ///
    /// # Errors
    /// [`Error::Length`] as for sealing; [`Error::Authentication`] when `tag`
    /// does not match the plaintext the key stream reveals, in which case
    /// `buffer` is zeroed.
    pub fn decrypt_in_place_detached(
        &self,
        nonce: &[u8; NONCE_LEN],
        aad: &[u8],
        buffer: &mut [u8],
        tag: &[u8; TAG_LEN],
    ) -> Result<(), Error> {
        check_lengths(aad.len() as u64, buffer.len() as u64)?;
        let mut expected = *tag;
        self.master
            .siv_message::<false>((nonce, aad), buffer, &mut expected);
        if constant_time_eq(&expected, tag) {
            Ok(())
        } else {
            purrdf_hash::wipe_secret(buffer);
            Err(Error::Authentication)
        }
    }
}

pub(crate) fn check_lengths(aad: u64, text: u64) -> Result<(), Error> {
    if text > Aes256GcmSiv::P_MAX || aad > Aes256GcmSiv::A_MAX {
        Err(Error::Length)
    } else {
        Ok(())
    }
}
