// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! RFC 9180 single-shot HPKE base mode for P8's registered suite.

use aes_gcm::{
    Aes256Gcm, Nonce,
    aead::{AeadInOut, KeyInit},
};
use purrdf_hash::SecretArray;

use super::cipher::{SegmentKey, hmac};
use super::{RecipientPublicKey, RecipientSecretKey};

const VERSION: &[u8] = b"HPKE-v1";
const SUITE: &[u8] = b"HPKE\x64\x7a\x00\x01\x00\x02";

/// The registered suite's encapsulation and encrypted segment key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WrappedKey {
    /// 1,120-byte X-Wing ciphertext.
    pub encapsulation: [u8; 1120],
    /// The encrypted 32-byte segment key followed by its authentication tag.
    pub wrapped: [u8; 48],
}

/// HPKE authentication or encryption failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WrapError;
impl std::fmt::Display for WrapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GTS recipient key wrap failed")
    }
}
impl std::error::Error for WrapError {}
impl purrdf_hash::error::StructuredError for WrapError {
    fn visit<'error>(&'error self, visitor: &mut dyn purrdf_hash::error::ErrorVisitor<'error>) {
        visitor.variant("gts-recipient-wrap");
    }
}

fn key_and_nonce(
    shared: &[u8; 32],
    opener: &[u8; 32],
    recipient: &[u8; 32],
    target: &[u8; 32],
) -> (SecretArray<u8, 32>, aes_gcm::aead::Nonce<Aes256Gcm>) {
    let info = hmac(
        &[],
        &[
            VERSION,
            SUITE,
            b"info_hash",
            &[0x84, 0x58, 0x20],
            opener,
            &[1, 0x58, 0x20],
            recipient,
            &[0x58, 0x20],
            target,
        ],
    );
    let psk = hmac(&[], &[VERSION, SUITE, b"psk_id_hash"]);
    let secret = hmac(shared, &[VERSION, SUITE, b"secret"]);
    let expand = |length: u8, label: &[u8]| {
        hmac(
            &secret[..],
            &[
                &[0, length],
                VERSION,
                SUITE,
                label,
                &[0],
                &psk[..],
                &info[..],
                &[1],
            ],
        )
    };
    let key = expand(32, b"key");
    let full = expand(12, b"base_nonce");
    let mut nonce = Nonce::default();
    nonce.copy_from_slice(&full[..12]);
    (key, nonce)
}
impl RecipientPublicKey {
    /// Wrap a segment key under this recipient and the named segment opener and target.
    /// Supply 64 fresh random bytes for each wrap.
    ///
    /// # Errors
    /// Returns the encryption backend failure.
    pub fn wrap(
        &self,
        opener: &[u8; 32],
        target: &[u8; 32],
        segment: &SegmentKey,
        randomness: &[u8; 64],
    ) -> Result<WrappedKey, WrapError> {
        let (encapsulation, shared) = self.encapsulate(randomness);
        let (key, nonce) = key_and_nonce(&shared, opener, &self.identifier(), target);
        let mut wrapped = [0; 48];
        wrapped[..32].copy_from_slice(segment.raw.bytes());
        let tag = Aes256Gcm::new((&*key).into())
            .encrypt_inout_detached(&nonce, &[], (&mut wrapped[..32]).into())
            .map_err(|_| WrapError)?;
        wrapped[32..].copy_from_slice(&tag);
        Ok(WrappedKey {
            encapsulation,
            wrapped,
        })
    }
}
impl RecipientSecretKey {
    /// Open a recipient entry with its P8 wrap label.
    /// # Errors
    /// Returns a wrap failure for an invalid ciphertext or a mismatched label.
    pub fn unwrap_key(
        &self,
        opener: &[u8; 32],
        target: &[u8; 32],
        packet: &WrappedKey,
    ) -> Result<SegmentKey, WrapError> {
        let shared = self.decapsulate(&packet.encapsulation);
        let (key, nonce) = key_and_nonce(&shared, opener, &self.public_key().identifier(), target);
        let mut material = SecretArray::new([0; 32]);
        material.copy_from_slice(&packet.wrapped[..32]);
        Aes256Gcm::new((&*key).into())
            .decrypt_inout_detached(
                &nonce,
                &[],
                material.as_mut_slice().into(),
                (&packet.wrapped[32..].as_chunks::<16>().0[0]).into(),
            )
            .map_err(|_| WrapError)?;
        Ok(SegmentKey::from_material(material))
    }
}
