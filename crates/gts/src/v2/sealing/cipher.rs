// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P8 sections 5 and 6. The two derived keys have independent purposes.

use std::collections::TryReserveError;
use std::io::{self, Cursor, Write};

use crate::v2::WireError;
use crate::v2::{ReadFailure, read::Plaintext, signature::VerificationBudget};
use purrdf_aes::Aes256GcmSiv;
use purrdf_ed25519::constant_time_eq;
use purrdf_hash::{SecretArray, sha2::Sha256};
use purrdf_lex::cbor::head;

/// RFC 2104 over chunks, avoiding a plaintext-sized concatenation.
pub(in crate::v2) fn hmac(key: &[u8], parts: &[&[u8]]) -> SecretArray<u8, 32> {
    let mut pad = SecretArray::new([0u8; 64]);
    if key.len() > 64 {
        pad[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        pad[..key.len()].copy_from_slice(key);
    }
    for b in &mut pad[..] {
        *b ^= 0x36;
    }
    let mut inner = Sha256::new();
    inner.update(&pad[..]);
    for part in parts {
        inner.update(part);
    }
    let inner_digest = SecretArray::new(inner.finalize());
    for b in &mut pad[..] {
        *b ^= 0x36 ^ 0x5c;
    }
    let mut outer = Sha256::new();
    outer.update(&pad[..]);
    outer.update(&inner_digest[..]);
    SecretArray::new(outer.finalize())
}

/// Private identity for failed-opening counts shared across names and segments.
#[derive(Clone, Debug)]
pub(super) struct KeyMaterial(SecretArray<u8, 32>);

impl KeyMaterial {
    pub(super) fn bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl PartialEq for KeyMaterial {
    fn eq(&self, other: &Self) -> bool {
        constant_time_eq(self.bytes(), other.bytes())
    }
}
impl Eq for KeyMaterial {}
impl std::hash::Hash for KeyMaterial {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        state.write(self.bytes());
    }
}

/// A caller-supplied opaque 32-byte P8 key. Key identifiers are supplied separately.
#[derive(Clone, Debug)]
pub struct SegmentKey {
    pub(super) raw: KeyMaterial,
    aead: SecretArray<u8, 32>,
    commitment: SecretArray<u8, 32>,
}
impl SegmentKey {
    /// Import a uniform key or a key derived from a secret of at least 256 bits.
    #[must_use]
    pub fn from_bytes(key: [u8; 32]) -> Self {
        Self::from_material(SecretArray::new(key))
    }

    pub(super) fn from_material(raw: SecretArray<u8, 32>) -> Self {
        let prk = hmac(&[0; 32], &[&raw[..]]);
        Self {
            raw: KeyMaterial(raw),
            aead: hmac(&prk[..], &[&[0x82, 1, 1, 1]]),
            commitment: hmac(&prk[..], &[&[0x82, 1, 2, 1]]),
        }
    }

    /// Encode and seal an inner frame under its assigned public address.
    /// The reservation supplies the next global use of this key across holders.
    /// # Errors
    /// Returns [`SealError::Nesting`] when the clear inner record stands deeper
    /// than the format admits, before a key use is reserved; otherwise returns
    /// record encoding, context, length, reservation or encryption failures.
    pub fn seal_frame(
        &self,
        address: SealAddress<'_>,
        inner: super::InnerFrame<'_>,
        reserve: impl FnOnce() -> io::Result<u64>,
    ) -> Result<SealedPayload, SealError> {
        // Refused before the key's next use is reserved, so no seal is spent on an over-deep record.
        if !inner.within_nesting() {
            return Err(SealError::Nesting);
        }
        self.seal_within_format(address, inner, reserve)
    }

    /// Seals an inner frame without the nesting check. Only the reader's
    /// refusal of an over-deep sealed payload is tested through it.
    #[cfg(test)]
    pub(crate) fn seal_frame_beyond_nesting(
        &self,
        address: SealAddress<'_>,
        inner: super::InnerFrame<'_>,
        reserve: impl FnOnce() -> io::Result<u64>,
    ) -> Result<SealedPayload, SealError> {
        self.seal_within_format(address, inner, reserve)
    }

    fn seal_within_format(
        &self,
        address: SealAddress<'_>,
        inner: super::InnerFrame<'_>,
        reserve: impl FnOnce() -> io::Result<u64>,
    ) -> Result<SealedPayload, SealError> {
        let mut storage = [0; 160];
        let ad = address.encode(&mut storage)?;
        let payload_length = inner.payload.len();
        let encoded = super::InnerFrame::encoded_size(inner.content.len(), payload_length)?;
        let padded = padded_size(encoded)?;
        let mut clear = Plaintext(Vec::new());
        let body = &mut clear.0;
        body.try_reserve_exact(padded + 16)?;
        inner.write(body)?;
        debug_assert_eq!(body.len(), encoded);
        if reserve().map_err(SealError::Reservation)? >= 1 << 32 {
            return Err(SealError::Usage);
        }
        body.resize(padded, 0);
        let sv = hmac(&self.commitment[..], &[ad, body]);
        let cipher = Aes256GcmSiv::new(&self.aead);
        let nonce = &sv.as_chunks::<12>().0[0];
        let tag = cipher
            .encrypt_in_place_detached(nonce, ad, body.as_mut_slice())
            .map_err(|_| SealError::Aead)?;
        body.extend_from_slice(&tag);
        Ok(SealedPayload {
            synthetic: *sv,
            ciphertext: std::mem::take(body),
        })
    }

    /// Open a P8 ciphertext and lend the authenticated, decoded frame to its consumer.
    ///
    /// The caller supplies the address after verifying the envelope and admitting its key.
    /// The ciphertext must fit the stored-byte limit before decryption. The containing reader
    /// checks the other envelope fields and enforces the per-read failed-opening allowance.
    /// # Errors
    /// Returns authentication, commitment, grammar, padding, capacity or content-integrity failure.
    pub fn open_frame<T>(
        &self,
        address: SealAddress<'_>,
        synthetic: &[u8; 32],
        ciphertext: &[u8],
        registry: std::num::NonZeroU64,
        budget: &mut crate::v2::PayloadBudget,
        consume: impl FnOnce(super::OpenedInner<'_>) -> T,
    ) -> Result<T, ReadFailure> {
        let stored_length = ciphertext.len() as u64;
        if !budget.admits_content(stored_length) {
            return Err(ReadFailure::PayloadRefusal(
                crate::v2::PayloadRefusal::StoredSize(stored_length),
            ));
        }
        let plain = self.open_padded(address, synthetic, ciphertext, None)?;
        super::OpenedInner::decode(plain.as_slice(), registry, budget, |_| {}).map(consume)
    }

    /// Authenticate the ciphertext and the complete synthetic value before interpreting the plaintext.
    ///
    /// # Errors
    /// Returns a length, AEAD, commitment, encoding or allocation refusal.
    pub(super) fn open_padded(
        &self,
        address: SealAddress<'_>,
        sv: &[u8; 32],
        ciphertext: &[u8],
        verification: Option<&dyn VerificationBudget>,
    ) -> Result<Plaintext, ReadFailure> {
        if ciphertext.len() <= 16 || ciphertext.len() > (1 << 27) + 16 {
            return Err(ReadFailure::Seal(SealError::Length));
        }
        let mut storage = [0u8; 160];
        let ad = address.encode(&mut storage).map_err(ReadFailure::Seal)?;
        let (body, tag) = ciphertext.split_at(ciphertext.len() - 16);
        let charge = || {
            verification.map_or(Ok(()), |budget| {
                budget
                    .hash((ad.len() + body.len()) as u64)
                    .map_err(ReadFailure::Stopped)
            })
        };
        charge()?;
        let mut result = Plaintext::copy_of(body)
            .map_err(|error| ReadFailure::Seal(SealError::Allocation(error)))?;
        let cipher = Aes256GcmSiv::new(&self.aead);
        if cipher
            .decrypt_in_place_detached(
                &sv.as_chunks::<12>().0[0],
                ad,
                result.0.as_mut_slice(),
                &tag.as_chunks::<16>().0[0],
            )
            .is_err()
        {
            return Err(ReadFailure::Seal(SealError::Aead));
        }
        charge()?;
        if !constant_time_eq(
            sv,
            &hmac(&self.commitment[..], &[ad, result.as_slice()])[..],
        ) {
            return Err(ReadFailure::Seal(SealError::Commitment));
        }
        Ok(result)
    }
}

/// The public P8 associated data for one position in a segment.
#[derive(Clone, Copy, Debug)]
pub struct SealAddress<'a> {
    /// Effective P1 opener of this segment.
    pub opener: &'a [u8; 32],
    /// Independently chosen opaque key name in the published table.
    pub key_id: &'a [u8; 32],
    /// Writer-chosen separation between files.
    pub context: &'a [u8],
    /// Table index of the segment key.
    pub index: u64,
    /// Ordinary-frame ordinal within the segment.
    pub ordinal: u64,
}
impl SealAddress<'_> {
    fn encode(self, out: &mut [u8; 160]) -> Result<&[u8], SealError> {
        if self.context.len() > 64 {
            return Err(SealError::Context);
        }
        let mut w = Cursor::new(&mut out[..]);
        w.write_all(&[0x85])?;
        for field in [&self.opener[..], &self.key_id[..], self.context] {
            head::write_bytes(&mut w, field)?;
        }
        head::write_head(&mut w, head::UNSIGNED, self.index)?;
        head::write_head(&mut w, head::UNSIGNED, self.ordinal)?;
        let n = w.position() as usize;
        Ok(&out[..n])
    }
}

/// Public outputs of a single seal.
#[derive(Debug)]
pub struct SealedPayload {
    /// Full P8 synthetic commitment, including the 12-byte nonce prefix.
    pub synthetic: [u8; 32],
    /// Ciphertext followed by its 16-byte tag.
    pub ciphertext: Vec<u8>,
}

/// A typed refusal of the P8 opening or sealing operation.
#[derive(Debug)]
#[non_exhaustive]
pub enum SealError {
    /// The key has exhausted its global count of seals.
    Usage,
    /// Context exceeds the registered bound.
    Context,
    /// Length is outside the P8 bounds.
    Length,
    /// GCM-SIV authentication failed.
    Aead,
    /// The complete synthetic value disagrees.
    Commitment,
    /// Allocation was refused.
    Allocation(TryReserveError),
    /// The clear inner record violates the wire grammar.
    Inner(WireError),
    /// Writing the encoded record or its associated data failed.
    Encoding(io::Error),
    /// The caller could not reserve the next use of this segment key.
    Reservation(io::Error),
    /// The clear inner record stands deeper than the format admits.
    Nesting,
}

purrdf_lex::variant_from!(SealError { Allocation(TryReserveError), Encoding(io::Error), Inner(WireError) });

impl std::fmt::Display for SealError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Usage => f.write_str("the segment key exhausted its seal allowance"),
            Self::Nesting => {
                f.write_str("the clear inner record stands deeper than the format admits")
            }
            Self::Context => f.write_str("the key context exceeds 64 bytes"),
            Self::Length => f.write_str("the sealed length is outside the cipher bounds"),
            Self::Aead => f.write_str("sealed ciphertext authentication failed"),
            Self::Commitment => f.write_str("the synthetic commitment differs"),
            Self::Allocation(e) => e.fmt(f),
            Self::Inner(e) => write!(f, "invalid inner frame ({e})"),
            Self::Encoding(e) => write!(f, "could not encode the seal ({e})"),
            Self::Reservation(e) => write!(f, "could not reserve a segment key use ({e})"),
        }
    }
}
impl std::error::Error for SealError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Allocation(e) => Some(e),
            Self::Inner(e) => Some(e),
            Self::Encoding(e) | Self::Reservation(e) => Some(e),
            _ => None,
        }
    }
}
impl purrdf_hash::error::StructuredError for SealError {
    purrdf_hash::error_visit! {
        Usage => "gts-v2-seal-usage" {},
        Context => "gts-v2-seal-context" {},
        Length => "gts-v2-seal-length" {},
        Aead => "gts-v2-seal-failed" { "reason" => Code("aead") },
        Commitment => "gts-v2-seal-failed" { "reason" => Code("commitment") },
        Allocation(cause) => "gts-v2-seal-allocation" { "cause" => Cause(cause) },
        Inner(cause) => "gts-v2-seal-inner" { "cause" => Cause(cause) },
        Encoding(cause) => "gts-v2-seal-encoding" { "cause" => Cause(cause) },
        Reservation(cause) => "gts-v2-seal-reservation" { "cause" => Cause(cause) },
        Nesting => "gts-v2-seal-nesting" {},
    }
}

pub(super) fn padded_size(n: usize) -> Result<usize, SealError> {
    if n > (1 << 27) {
        return Err(SealError::Length);
    }
    if n < 2 {
        return Ok(n);
    }
    let e = n.ilog2();
    let quantum = 1usize << e.saturating_sub(e.ilog2() + 1);
    Ok(n.next_multiple_of(quantum))
}

#[cfg(test)]
mod tests {
    use super::*;
    use purrdf_hash::hex;
    use purrdf_lex::json;

    #[test]
    fn registered_hmac_schedule_and_aead_vectors() {
        let h = json::read(include_str!(
            "../../../tests/fixtures/v2/P8/p8-hmac-kat.json"
        ))
        .unwrap();
        for case in h["cases"].as_array().unwrap() {
            let key = hex::decode(case["key"].as_str().unwrap()).unwrap();
            let message = hex::decode(case["message"].as_str().unwrap()).unwrap();
            assert_eq!(
                *hmac(&key, &[&message]),
                hex::decode_32(case["hmac_sha256"].as_str().unwrap()).unwrap()
            );
        }
        let schedule = json::read(include_str!(
            "../../../tests/fixtures/v2/P8/p8-key-schedule.json"
        ))
        .unwrap();
        let case = &schedule["cases"][0];
        let get = |name: &str| hex::decode_32(case[name].as_str().unwrap()).unwrap();
        let key = SegmentKey::from_bytes(get("segment_key"));
        assert_eq!(*key.aead, get("k_aead"));
        assert_eq!(*key.commitment, get("k_commit"));
        let kat = json::read(include_str!(
            "../../../tests/fixtures/v2/P8/p8-aead-kat.json"
        ))
        .unwrap();
        for case in kat["cases"].as_array().unwrap() {
            let bytes = |name: &str| hex::decode(case[name].as_str().unwrap()).unwrap();
            let cipher = Aes256GcmSiv::new(&bytes("key").try_into().unwrap());
            let nonce: [u8; 12] = bytes("nonce").try_into().unwrap();
            let mut plaintext = bytes("plaintext");
            let tag = cipher
                .encrypt_in_place_detached(&nonce, &bytes("aad"), plaintext.as_mut_slice())
                .unwrap();
            plaintext.extend_from_slice(&tag);
            assert_eq!(plaintext, bytes("result"));
        }
    }
}
