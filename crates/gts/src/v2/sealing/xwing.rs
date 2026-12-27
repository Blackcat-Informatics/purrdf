// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! X-Wing draft 11, the hybrid KEM for P8 recipient key wrapping.

use crate::mlkem::{MlKem, check_public_coefficients};
use purrdf_ed25519::x25519;
use purrdf_hash::{
    SecretArray,
    blake3::Hasher,
    sha3::{Sha3_256, Shake256},
};

type MlKem768 = MlKem<3, 10, 4>;
const BASE: [u8; 32] = {
    let mut base = [0u8; 32];
    base[0] = 9;
    base
};

/// A noncanonical coefficient in the ML-KEM-768 part of an X-Wing key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecipientKeyError {
    /// Index among the 768 encoded coefficients.
    pub coefficient: usize,
    /// Encoded value at or above the field modulus.
    pub value: u16,
}
impl std::fmt::Display for RecipientKeyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "recipient public coefficient {} is outside the field: {}",
            self.coefficient, self.value
        )
    }
}
impl std::error::Error for RecipientKeyError {}
impl thin_rust_error::StructuredError for RecipientKeyError {
    thin_rust_error::error_visit! {
        @record self {coefficient,value}=>"gts-recipient-public-key"{
            "coefficient"=>Unsigned(self.coefficient as u128),
            "value"=>Unsigned(u128::from(self.value)),
        }
    }
}

/// A recipient key refused before the writer can produce a P8 entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RecipientInputError {
    /// The supplied byte length differs from the P8-60 width.
    Length(usize),
    /// The encapsulation key is invalid.
    Key(RecipientKeyError),
}

impl std::fmt::Display for RecipientInputError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Length(length) => write!(f, "expected 1216 recipient key bytes, got {length}"),
            Self::Key(cause) => cause.fmt(f),
        }
    }
}

impl std::error::Error for RecipientInputError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Key(cause) => Some(cause),
            Self::Length(_) => None,
        }
    }
}

impl thin_rust_error::StructuredError for RecipientInputError {
    thin_rust_error::error_visit! {
        Length(length) => "gts-recipient-key-length" { "length" => Unsigned(*length as u128) },
        Key(cause) => "gts-recipient-key-invalid" { "cause" => Cause(cause) },
    }
}

/// A checked X-Wing encapsulation key for HPKE base mode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecipientPublicKey([u8; 1216]);

impl TryFrom<&[u8]> for RecipientPublicKey {
    type Error = RecipientInputError;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        let raw = bytes
            .try_into()
            .map_err(|_| RecipientInputError::Length(bytes.len()))?;
        Self::from_bytes(raw).map_err(RecipientInputError::Key)
    }
}

impl RecipientPublicKey {
    /// Check the FIPS 203 encapsulation key modulus before admitting the recipient.
    ///
    /// # Errors
    /// Returns the first noncanonical coefficient.
    pub fn from_bytes(bytes: &[u8; 1216]) -> Result<Self, RecipientKeyError> {
        let (rows, _rho_and_x25519) = bytes.as_chunks::<384>();
        check_public_coefficients(rows)
            .map_err(|(coefficient, value)| RecipientKeyError { coefficient, value })?;
        Ok(Self(*bytes))
    }
    /// Complete X-Wing public key, with the Montgomery coordinate last.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 1216] {
        &self.0
    }
    /// P8 recipient key identifier for the registered suite.
    #[must_use]
    pub fn identifier(&self) -> [u8; 32] {
        let mut h = Hasher::new_derive_key("gts2 recipient key id");
        // Deterministic E([1, bytes(1216)]) prefix.
        h.update(&[0x82, 1, 0x59, 0x04, 0xc0]);
        h.update(&self.0);
        *h.finalize().as_bytes()
    }
    fn coordinate(&self) -> &[u8; 32] {
        // The fixed 1216-byte encoding has exactly 32 bytes after its ML-KEM key.
        &self.0[1184..].as_chunks::<32>().0[0]
    }
    /// Encapsulate using the caller's fresh, uniformly random 64-byte seed.
    #[must_use]
    pub fn encapsulate(&self, randomness: &[u8; 64]) -> ([u8; 1120], SecretArray<u8, 32>) {
        let halves = randomness.as_chunks::<32>().0;
        let (m, ephemeral) = (&halves[0], &halves[1]);
        let ct_x = x25519(ephemeral, &BASE);
        let ss_x = SecretArray::new(x25519(ephemeral, self.coordinate()));
        let mut encoded = [0; 1120];
        let ss_m = MlKem768::encapsulate(&self.0[..1184], m, &mut encoded[..1088]);
        encoded[1088..].copy_from_slice(&ct_x);
        (encoded, combine(&ss_m, &ss_x, &ct_x, self.coordinate()))
    }
}

/// Expanded X-Wing recipient key. Expansion is reused across key-table entries.
pub struct RecipientSecretKey {
    mlkem: SecretArray<u8, 2400>,
    scalar: SecretArray<u8, 32>,
    public: RecipientPublicKey,
}
impl RecipientSecretKey {
    /// Expand a caller-controlled X-Wing decapsulation seed.
    #[must_use]
    pub fn from_seed(seed: &[u8; 32]) -> Self {
        let mut mlkem_seed = SecretArray::new([0; 64]);
        let mut scalar = SecretArray::new([0; 32]);
        let mut hash = Shake256::new();
        hash.update(seed);
        let mut reader = hash.finalize();
        reader.squeeze(&mut mlkem_seed[..]);
        reader.squeeze(&mut scalar[..]);
        let mut mlkem = SecretArray::new([0; 2400]);
        let mut public = [0; 1216];
        MlKem768::generate_key(&mlkem_seed, &mut mlkem[..], &mut public[..1184]);
        public[1184..].copy_from_slice(&x25519(&scalar, &BASE));
        Self {
            mlkem,
            scalar,
            public: RecipientPublicKey(public),
        }
    }
    /// The exact encapsulation key matching the held seed.
    #[must_use]
    pub const fn public_key(&self) -> &RecipientPublicKey {
        &self.public
    }
    /// Derive the shared secret of a fixed-length X-Wing ciphertext.
    #[must_use]
    pub fn decapsulate(&self, ciphertext: &[u8; 1120]) -> SecretArray<u8, 32> {
        let (ct_m, ct_x) = ciphertext.split_at(1088);
        let ss_m = MlKem768::decapsulate(&self.mlkem[..], &ct_m.as_chunks::<1088>().0[0]);
        let ct_x = &ct_x.as_chunks::<32>().0[0];
        let ss_x = SecretArray::new(x25519(&self.scalar, ct_x));
        combine(&ss_m, &ss_x, ct_x, self.public.coordinate())
    }
}

fn combine(
    mlkem: &[u8; 32],
    dh: &[u8; 32],
    ephemeral: &[u8; 32],
    receiver: &[u8; 32],
) -> SecretArray<u8, 32> {
    let mut h = Sha3_256::new();
    for block in [mlkem, dh, ephemeral, receiver] {
        h.update(block);
    }
    h.update(b"\\.//^\\");
    SecretArray::new(h.finalize())
}

purrdf_hash::debug_non_exhaustive!(RecipientSecretKey {});
