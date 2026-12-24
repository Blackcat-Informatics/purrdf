// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! RFC 9180 single-shot HPKE base mode for P8's registered suite.

use purrdf_aes::Aes256Gcm;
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
) -> (SecretArray<u8, 32>, [u8; 12]) {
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
    let mut nonce = [0u8; 12];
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
        let tag = Aes256Gcm::new(&key)
            .encrypt_in_place_detached(&nonce, &[], &mut wrapped[..32])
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
        self.unwrap_material(opener, target, packet)
            .map(SegmentKey::from_material)
    }

    /// The KEM and the fixed HPKE schedule run for each held wrap.
    /// Derive the segment keys only after the wrap authenticates.
    pub(super) fn unwrap_bounded(
        &self,
        opener: &[u8; 32],
        target: &[u8; 32],
        packet: &WrappedKey,
        budget: Option<&dyn crate::v2::signature::VerificationBudget>,
    ) -> Result<Result<SegmentKey, WrapError>, crate::v2::read::ReadStop> {
        let Some(budget) = budget else {
            return Ok(self.unwrap_key(opener, target, packet));
        };
        budget.hash(packet.encapsulation.len() as u64)?;
        budget.hash(5 + self.public_key().as_bytes().len() as u64)?;
        let label = (VERSION.len() + SUITE.len()) as u64;
        // Labelled extracts, expansions and the 32-byte AEAD message.
        for length in [
            label + 9 + 104,
            label + 11,
            label + 6,
            2 + label + 3 + 65 + 1,
            2 + label + 10 + 65 + 1,
            32,
        ] {
            budget.hash(length)?;
        }
        let material = match self.unwrap_material(opener, target, packet) {
            Ok(material) => material,
            Err(error) => return Ok(Err(error)),
        };
        // P8 section 5 extracts the segment secret and expands two keys.
        for length in [32, 4, 4] {
            budget.hash(length)?;
        }
        Ok(Ok(SegmentKey::from_material(material)))
    }

    fn unwrap_material(
        &self,
        opener: &[u8; 32],
        target: &[u8; 32],
        packet: &WrappedKey,
    ) -> Result<SecretArray<u8, 32>, WrapError> {
        let shared = self.decapsulate(&packet.encapsulation);
        let (key, nonce) = key_and_nonce(&shared, opener, &self.public_key().identifier(), target);
        let mut material = SecretArray::new([0; 32]);
        material.copy_from_slice(&packet.wrapped[..32]);
        Aes256Gcm::new(&key)
            .decrypt_in_place_detached(
                &nonce,
                &[],
                material.as_mut_slice(),
                &packet.wrapped[32..].as_chunks::<16>().0[0],
            )
            .map_err(|_| WrapError)?;
        Ok(material)
    }
}

// P8's public wrap known answer uses the fixed 00..1f seed and segment
// material and 80..bf encapsulation randomness. Expose its intermediate
// values only for this deterministic test, never for a caller's key.
#[cfg(test)]
pub(in crate::v2) fn wrap_known_answer(
    opener: &[u8; 32],
    target: &[u8; 32],
    packet: &WrappedKey,
) -> purrdf_lex::json::Value {
    use purrdf_hash::hex;
    use purrdf_lex::json::Value as Json;
    let seed = std::array::from_fn(|i| u8::try_from(i).unwrap());
    let eseed = std::array::from_fn(|i| 0x80 + u8::try_from(i).unwrap());
    let secret = RecipientSecretKey::from_seed(&seed);
    let public = secret.public_key();
    let id = public.identifier();
    let (enc, shared) = public.encapsulate(&eseed);
    let computed = public
        .wrap(opener, target, &SegmentKey::from_bytes(seed), &eseed)
        .unwrap();
    assert_eq!(computed.encapsulation, enc);
    assert_eq!(&computed, packet);
    let unwrapped = secret.unwrap_material(opener, target, &computed).unwrap();
    let (key, nonce) = key_and_nonce(&shared, opener, &id, target);
    let info = [
        &[0x84, 0x58, 0x20][..],
        opener,
        &[1, 0x58, 0x20],
        &id,
        &[0x58, 0x20],
        target,
    ]
    .concat();
    let encode = |bytes: &[u8]| Json::String(hex::encode(bytes));
    Json::object([
        ("pk", encode(public.as_bytes())),
        ("recipient_key_id", encode(&id)),
        ("info", encode(&info)),
        ("shared_secret", encode(&*shared)),
        ("key", encode(&*key)),
        ("base_nonce", encode(&nonce)),
        ("encapsulation", encode(&computed.encapsulation)),
        ("wrapped", encode(&computed.wrapped)),
        ("unwrapped_sk", encode(&*unwrapped)),
    ])
}
