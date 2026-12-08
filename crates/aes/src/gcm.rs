// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! AES-256-GCM (NIST SP 800-38D) with a 96-bit nonce and a 128-bit tag.

use core::fmt;

use purrdf_ed25519::constant_time_eq;

use crate::backend::{Backend, BackendUnavailable};
use crate::engine::{Keys, PolyKey};
use crate::error::Error;
use crate::{KEY_LEN, NONCE_LEN, TAG_LEN};

/// AES-256-GCM under one key.
///
/// Construction expands the key and derives the hash key once; sealing and
/// opening then take `&self`.
pub struct Aes256Gcm {
    keys: Keys,
    hash: PolyKey,
}

impl fmt::Debug for Aes256Gcm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Aes256Gcm").finish_non_exhaustive()
    }
}

impl Aes256Gcm {
    /// The longest plaintext in bytes: `2^36 - 32` (SP 800-38D section 5.2.1.1).
    pub const P_MAX: u64 = (1 << 36) - 32;
    /// The longest associated data in bytes: `2^61 - 1`. SP 800-38D section
    /// 5.2.1.1 bounds it by `2^64 - 1` bits, the most the 64-bit length field of
    /// the final block holds.
    pub const A_MAX: u64 = (1 << 61) - 1;

    /// A cipher on the path [`Backend::selected`] names.
    #[must_use]
    pub fn new(key: &[u8; KEY_LEN]) -> Self {
        let engine = Backend::selected()
            .engine()
            .expect("the selected path is available by construction");
        Self::on(engine, key)
    }

    /// A cipher pinned to `backend`.
    ///
    /// # Errors
    /// [`BackendUnavailable`] when this processor cannot run the path.
    pub fn with_backend(key: &[u8; KEY_LEN], backend: Backend) -> Result<Self, BackendUnavailable> {
        backend
            .engine()
            .map(|engine| Self::on(engine, key))
            .ok_or(BackendUnavailable(backend))
    }

    fn on(engine: crate::engine::Engine, key: &[u8; KEY_LEN]) -> Self {
        let keys = Keys::new(engine, key);
        let h = keys.encrypt_block(&[0; 16]);
        let hash = PolyKey::for_ghash(engine, &h);
        Self { keys, hash }
    }

    /// Encrypts `buffer` in place and returns the tag over `aad` and the
    /// ciphertext.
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
        check(aad, buffer)?;
        Ok(self
            .keys
            .gcm_message::<true>(&self.hash, nonce, aad, buffer))
    }

    /// Decrypts `buffer` in place after authenticating it against `tag`.
    ///
    /// # Errors
    /// [`Error::Length`] as for sealing; [`Error::Authentication`] when `tag`
    /// does not match, in which case `buffer` is zeroed.
    pub fn decrypt_in_place_detached(
        &self,
        nonce: &[u8; NONCE_LEN],
        aad: &[u8],
        buffer: &mut [u8],
        tag: &[u8; TAG_LEN],
    ) -> Result<(), Error> {
        check(aad, buffer)?;
        let expected = self
            .keys
            .gcm_message::<false>(&self.hash, nonce, aad, buffer);
        if constant_time_eq(&expected, tag) {
            Ok(())
        } else {
            purrdf_hash::wipe_secret(buffer);
            Err(Error::Authentication)
        }
    }
}

fn check(aad: &[u8], text: &[u8]) -> Result<(), Error> {
    check_lengths(aad.len() as u64, text.len() as u64)
}

pub(crate) fn check_lengths(aad: u64, text: u64) -> Result<(), Error> {
    if text > Aes256Gcm::P_MAX || aad > Aes256Gcm::A_MAX {
        Err(Error::Length)
    } else {
        Ok(())
    }
}
