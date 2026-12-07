// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! `purrdf-aes` — PurRDF's native AES-256 authenticated encryption.
//!
//! | Type | Algorithm | Specification |
//! |---|---|---|
//! | [`Aes256Gcm`] | AES-256 in Galois/Counter Mode, 96-bit nonce, 128-bit tag | NIST SP 800-38D |
//! | [`Aes256GcmSiv`] | AES-256-GCM-SIV, nonce-misuse-resistant, 96-bit nonce, 128-bit tag | RFC 8452 |
//!
//! Both seal and open a buffer in place and keep the tag apart from it. A
//! failed opening returns [`Error::Authentication`] and leaves the buffer
//! zeroed: unauthenticated plaintext is never handed back.
//!
//! Optimization guide: <https://blackcat-informatics.github.io/purrdf/guides/crates/aes.html>
//!
//! # Paths
//!
//! The kernel is chosen once per process, from the processor, and every path
//! computes the same bytes ([`Backend`]):
//!
//! | Path | Needs | Runs |
//! |---|---|---|
//! | `x86-vaes` | x86-64 `aes`, `pclmulqdq`, `vaes`, `vpclmulqdq`, `avx2` | two blocks per vector register |
//! | `x86-aesni` | x86-64 `aes`, `pclmulqdq`, `ssse3`, `sse4.1` | eight blocks in flight, one aggregated GHASH reduction per eight |
//! | `aarch64-aes` | Armv8 `aes` and `pmull` | the same shape on NEON |
//! | `portable` | nothing | bit-sliced AES and integer carry-less multiply, safe Rust, `wasm32` included |
//!
//! GHASH and POLYVAL are one carry-less-multiply kernel: GHASH is POLYVAL on
//! byte-reversed blocks under a transformed key (RFC 8452 appendix A).
//!
//! # Side channels
//!
//! No path branches on, or indexes memory by, a key, a nonce, the data or an
//! intermediate value. The portable path evaluates the S-box as a Boolean
//! circuit on bit planes and multiplies polynomials with masked integer
//! multiplications; the hardware paths use instructions with data-independent
//! timing. Lengths are public. The tag comparison reads every byte. The round
//! keys and hash-key powers a cipher value holds are overwritten when it is
//! dropped, and so are the per-nonce GCM-SIV keys of the portable and Arm paths.
//! The x86 GCM-SIV kernels derive those per-nonce keys in registers and on the
//! stack, and every path leaves register and stack copies the crate does not
//! overwrite. The routines are written to run in time independent of secrets;
//! the crate does not claim protection against fault injection or
//! power analysis.

#![deny(unsafe_code)]

mod backend;
mod engine;
mod error;
mod gcm;
mod siv;
mod soft;

// The processor kernels: the only code in the crate allowed `unsafe`.
#[cfg(target_arch = "x86_64")]
#[expect(
    unsafe_code,
    reason = "x86-64 AES-NI, VAES and carry-less-multiply kernels behind a detected-feature token"
)]
mod x86;

#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
#[expect(
    unsafe_code,
    reason = "Armv8 AES and PMULL kernels behind a detected-feature token"
)]
mod aarch64;

pub use backend::{Backend, BackendUnavailable};
pub use error::Error;
pub use gcm::Aes256Gcm;
pub use siv::Aes256GcmSiv;

/// One 128-bit block.
pub(crate) type Block = [u8; 16];

/// The AES-256 round count.
pub(crate) const ROUNDS: usize = 14;
/// The expanded AES-256 key in bytes: fifteen round keys.
pub(crate) const ROUND_KEY_BYTES: usize = 16 * (ROUNDS + 1);

/// The key length in bytes of both ciphers.
pub const KEY_LEN: usize = 32;
/// The nonce length in bytes of both ciphers.
pub const NONCE_LEN: usize = 12;
/// The tag length in bytes of both ciphers.
pub const TAG_LEN: usize = 16;

#[cfg(test)]
mod tests;
