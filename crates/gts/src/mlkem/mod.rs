// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! FIPS 203 ML-KEM-768 and ML-KEM-1024 with caller-supplied entropy.

mod math;
mod sampling;

use purrdf_ed25519::constant_time_eq;
use purrdf_hash::SecretArray;
use purrdf_hash::sha3::{Sha3_256, Sha3_512, Shake256};

const SHARED_SECRET_LENGTH: usize = 32;

pub(crate) fn check_public_coefficients(coefficients_bytes: &[u8]) -> Result<(), (usize, u16)> {
    let mut coefficients = [0; math::N];
    for (row, bytes) in coefficients_bytes.as_chunks::<384>().0.iter().enumerate() {
        crate::lattice::unpack(bytes, 12, None, &mut coefficients);
        for (column, &value) in coefficients.iter().enumerate() {
            if value >= math::Q {
                return Err((
                    row * math::N + column,
                    // The shared twelve-bit decoder returns 0..4096.
                    value as u16,
                ));
            }
        }
    }

    Ok(())
}

/// The two callers supply the FIPS 203 rank and ciphertext compression widths.
pub(crate) struct MlKem<const K: usize, const DU: usize, const DV: usize>;
impl<const K: usize, const DU: usize, const DV: usize> MlKem<K, DU, DV> {
    pub(crate) fn generate_key(seed: &[u8; 64], expanded: &mut [u8], public: &mut [u8]) {
        let sk_len = 384 * K;
        let pk_end = sk_len + public.len();
        pke_keygen::<K>(&seed[..32], &mut expanded[..sk_len], public);
        expanded[sk_len..pk_end].copy_from_slice(public);
        expanded[pk_end..pk_end + 32].copy_from_slice(&Sha3_256::digest(public));
        expanded[pk_end + 32..].copy_from_slice(&seed[32..]);
    }
    pub(crate) fn encapsulate(
        public: &[u8],
        message: &[u8; 32],
        ciphertext: &mut [u8],
    ) -> SecretArray<u8, 32> {
        let expanded = expand_message(message, &Sha3_256::digest(public));
        pke_encrypt::<K, DU, DV>(public, message, &expanded[32..], ciphertext);
        let mut secret = SecretArray::new([0; 32]);
        secret.copy_from_slice(&expanded[..32]);
        secret
    }
    pub(crate) fn decapsulate<const C: usize>(
        key: &[u8],
        ciphertext: &[u8; C],
    ) -> SecretArray<u8, 32> {
        let public_len = 384 * K + 32;
        let m = pke_decrypt::<K, DU, DV>(&key[..384 * K], ciphertext);
        let candidate = expand_message(&m[..], &key[384 * K + public_len..key.len() - 32]);
        let mut fallback = SecretArray::new([0; SHARED_SECRET_LENGTH]);
        let mut rejection = Shake256::new();
        rejection.update(&key[key.len() - 32..]);
        rejection.update(ciphertext);
        rejection.finalize().squeeze(&mut fallback[..]);
        let mut compared = SecretArray::new([0; C]);
        // Use the raw embedded encoding: §7.3 imposes no public modulus check.
        pke_encrypt::<K, DU, DV>(
            &key[384 * K..384 * K + public_len],
            &m[..],
            &candidate[32..],
            &mut compared[..],
        );
        let mask = SecretArray::new([core::hint::black_box(u8::from(constant_time_eq(
            ciphertext,
            &compared[..],
        )))
        .wrapping_neg()]);
        let mut secret = SecretArray::new([0; SHARED_SECRET_LENGTH]);
        for index in 0..SHARED_SECRET_LENGTH {
            secret[index] = (candidate[index] & mask[0]) | (fallback[index] & !mask[0]);
        }
        secret
    }
}

fn expand_message(message: &[u8], public_hash: &[u8]) -> SecretArray<u8, 64> {
    let mut hash = Sha3_512::new();
    hash.update(message);
    hash.update(public_hash);
    SecretArray::new(hash.finalize())
}

fn secret_vector<const K: usize>() -> [SecretArray<i32, { math::N }>; K] {
    std::array::from_fn(|_| SecretArray::new([0; math::N]))
}

/// Algorithm 13, expanding matrix rows on demand without retaining a matrix.
fn pke_keygen<const K: usize>(seed: &[u8], secret: &mut [u8], public: &mut [u8]) {
    let mut hash = Sha3_512::new();
    hash.update(seed);
    hash.update(&[K as u8]);
    let expanded = SecretArray::new(hash.finalize());
    let mut s = secret_vector::<K>();
    for (row, poly) in s.iter_mut().enumerate() {
        sampling::noise(&expanded[32..], row as u8, poly);
        math::Field::ntt(poly);
        crate::lattice::pack(poly, 12, None, &mut secret[row * 384..(row + 1) * 384]);
    }
    let mut entry = SecretArray::new([0; math::N]);
    for row in 0..K {
        let mut t = SecretArray::new([0; math::N]);
        sampling::noise(&expanded[32..], (K + row) as u8, &mut t);
        math::Field::ntt(&mut t);
        for (column, poly) in s.iter().enumerate() {
            sampling::matrix_entry(&expanded[..32], row as u8, column as u8, &mut entry);
            math::accumulate_product(&mut t, &entry, poly);
        }
        crate::lattice::pack(&t, 12, None, &mut public[row * 384..(row + 1) * 384]);
    }
    public[(384 * K)..].copy_from_slice(&expanded[..32]);
}

/// Algorithm 14. Public matrix entries are regenerated as needed; all secret
/// polynomial owners survive until their complete use and clear on drop.
fn pke_encrypt<const K: usize, const DU: usize, const DV: usize>(
    public: &[u8],
    message: &[u8],
    randomizer: &[u8],
    output: &mut [u8],
) {
    let mut y = secret_vector::<K>();
    for (row, poly) in y.iter_mut().enumerate() {
        sampling::noise(randomizer, row as u8, poly);
        math::Field::ntt(poly);
    }
    let rho = &public[(384 * K)..];
    let mut entry = SecretArray::new([0; math::N]);
    let mut noise = SecretArray::new([0; math::N]);
    for row in 0..K {
        let mut u = SecretArray::new([0; math::N]);
        for (column, poly) in y.iter().enumerate() {
            sampling::matrix_entry(rho, column as u8, row as u8, &mut entry);
            math::accumulate_product(&mut u, &entry, poly);
        }
        math::Field::inverse(&mut u);
        sampling::noise(randomizer, (K + row) as u8, &mut noise);
        for (value, error) in u.iter_mut().zip(noise.iter()) {
            *value = math::Field::add(*value, *error);
        }
        math::compress_encode(&u, DU, &mut output[row * 32 * DU..(row + 1) * 32 * DU]);
    }
    let mut v = SecretArray::new([0; math::N]);
    for (row, poly) in y.iter().enumerate() {
        math::decode(&public[row * 384..(row + 1) * 384], 12, &mut entry);
        math::accumulate_product(&mut v, &entry, poly);
    }
    math::Field::inverse(&mut v);
    sampling::noise(randomizer, (2 * K) as u8, &mut noise);
    let mut encoded_message = SecretArray::new([0; math::N]);
    math::decode_decompress(message, 1, &mut encoded_message);
    for ((value, error), message) in v.iter_mut().zip(noise.iter()).zip(encoded_message.iter()) {
        *value = math::Field::add(math::Field::add(*value, *error), *message);
    }
    math::compress_encode(&v, DV, &mut output[(32 * DU * K)..]);
}

/// Algorithm 15. Decode each vector coordinate under a scoped secret owner.
fn pke_decrypt<const K: usize, const DU: usize, const DV: usize>(
    secret: &[u8],
    ciphertext: &[u8],
) -> SecretArray<u8, 32> {
    let mut product = SecretArray::new([0; math::N]);
    let mut u = SecretArray::new([0; math::N]);
    let mut s = SecretArray::new([0; math::N]);
    for row in 0..K {
        math::decode_decompress(&ciphertext[row * 32 * DU..(row + 1) * 32 * DU], DU, &mut u);
        math::Field::ntt(&mut u);
        math::decode(&secret[row * 384..(row + 1) * 384], 12, &mut s);
        math::accumulate_product(&mut product, &s, &u);
    }
    math::Field::inverse(&mut product);
    let mut v = SecretArray::new([0; math::N]);
    math::decode_decompress(&ciphertext[(32 * DU * K)..], DV, &mut v);
    for (value, product) in v.iter_mut().zip(product.iter()) {
        *value = math::Field::sub(*value, *product);
    }
    let mut message = SecretArray::new([0; 32]);
    math::compress_encode(&v, 1, &mut message[..]);
    message
}
