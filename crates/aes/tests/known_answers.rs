// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Published AES-256-GCM (NIST CAVP) and AES-256-GCM-SIV (RFC 8452 appendix C)
//! answers on every execution path the processor runs, and the refusals that
//! keep each answer honest.

use purrdf_aes::{Aes256Gcm, Aes256GcmSiv, Backend, Error};
use purrdf_hash::Backend as _;

struct Vector {
    key: [u8; 32],
    nonce: [u8; 12],
    aad: Vec<u8>,
    plaintext: Vec<u8>,
    ciphertext: Vec<u8>,
    tag: [u8; 16],
}

fn vectors(text: &str) -> Vec<Vector> {
    let field = |s: &str| {
        if s == "-" {
            Vec::new()
        } else {
            purrdf_hash::hex::decode(s).expect("hex field")
        }
    };
    text.lines()
        .filter(|line| !line.starts_with('#') && !line.trim().is_empty())
        .map(|line| {
            let f: Vec<&str> = line.split(' ').collect();
            assert_eq!(f.len(), 6, "{line}");
            Vector {
                key: field(f[0]).try_into().unwrap(),
                nonce: field(f[1]).try_into().unwrap(),
                aad: field(f[2]),
                plaintext: field(f[3]),
                ciphertext: field(f[4]),
                tag: field(f[5]).try_into().unwrap(),
            }
        })
        .collect()
}

fn gcm() -> Vec<Vector> {
    vectors(include_str!("vectors/gcm256.txt"))
}

fn siv() -> Vec<Vector> {
    vectors(include_str!("vectors/gcm_siv256.txt"))
}

/// Every vector seals to its published ciphertext and tag, and opens back,
/// on each path; the set must be large enough to cover the partial-block and
/// multi-chunk shapes the kernels branch on.
#[test]
fn gcm_matches_the_nist_vectors_on_every_path() {
    let all = gcm();
    assert_eq!(all.len(), 375);
    for backend in Backend::all_available() {
        for v in &all {
            let cipher = Aes256Gcm::with_backend(&v.key, backend).unwrap();
            let mut buffer = v.plaintext.clone();
            let tag = cipher
                .encrypt_in_place_detached(&v.nonce, &v.aad, &mut buffer)
                .unwrap();
            assert_eq!(buffer, v.ciphertext, "{}", backend.name());
            assert_eq!(tag, v.tag, "{}", backend.name());
            cipher
                .decrypt_in_place_detached(&v.nonce, &v.aad, &mut buffer, &tag)
                .unwrap();
            assert_eq!(buffer, v.plaintext);
        }
    }
}

#[test]
fn gcm_siv_matches_the_rfc_8452_vectors_on_every_path() {
    let all = siv();
    assert_eq!(all.len(), 26);
    for backend in Backend::all_available() {
        for v in &all {
            let cipher = Aes256GcmSiv::with_backend(&v.key, backend).unwrap();
            let mut buffer = v.plaintext.clone();
            let tag = cipher
                .encrypt_in_place_detached(&v.nonce, &v.aad, &mut buffer)
                .unwrap();
            assert_eq!(buffer, v.ciphertext, "{}", backend.name());
            assert_eq!(tag, v.tag, "{}", backend.name());
            cipher
                .decrypt_in_place_detached(&v.nonce, &v.aad, &mut buffer, &tag)
                .unwrap();
            assert_eq!(buffer, v.plaintext);
        }
    }
}

/// A flipped tag, ciphertext, nonce or associated-data bit is refused and the
/// buffer holds no plaintext afterwards; the untouched neighbour of each opens.
#[test]
fn gcm_refuses_every_forgery_and_zeroes_the_buffer() {
    for backend in Backend::all_available() {
        for v in gcm().iter().filter(|v| v.plaintext.len() >= 20) {
            let cipher = Aes256Gcm::with_backend(&v.key, backend).unwrap();
            let open = |nonce: &[u8; 12], aad: &[u8], body: &[u8], tag: &[u8; 16]| {
                let mut buffer = body.to_vec();
                let result = cipher.decrypt_in_place_detached(nonce, aad, &mut buffer, tag);
                (result, buffer)
            };
            let (ok, plain) = open(&v.nonce, &v.aad, &v.ciphertext, &v.tag);
            assert_eq!(ok, Ok(()));
            assert_eq!(plain, v.plaintext);

            let mut tag = v.tag;
            tag[15] ^= 1;
            let mut nonce = v.nonce;
            nonce[0] ^= 1;
            let mut aad = v.aad.clone();
            aad.push(0);
            let mut body = v.ciphertext.clone();
            let last = body.len() - 1;
            body[last] ^= 0x80;
            for (result, buffer) in [
                open(&v.nonce, &v.aad, &v.ciphertext, &tag),
                open(&nonce, &v.aad, &v.ciphertext, &v.tag),
                open(&v.nonce, &aad, &v.ciphertext, &v.tag),
                open(&v.nonce, &v.aad, &body, &v.tag),
            ] {
                assert_eq!(result, Err(Error::Authentication));
                assert!(
                    buffer.iter().all(|&b| b == 0),
                    "plaintext escaped a failed opening"
                );
            }
        }
    }
}

/// The same refusals for GCM-SIV, which authenticates the plaintext the key
/// stream reveals and so must still wipe it.
#[test]
fn gcm_siv_refuses_every_forgery_and_zeroes_the_buffer() {
    for backend in Backend::all_available() {
        for v in siv().iter().filter(|v| v.plaintext.len() >= 8) {
            let cipher = Aes256GcmSiv::with_backend(&v.key, backend).unwrap();
            let open = |nonce: &[u8; 12], aad: &[u8], body: &[u8], tag: &[u8; 16]| {
                let mut buffer = body.to_vec();
                let result = cipher.decrypt_in_place_detached(nonce, aad, &mut buffer, tag);
                (result, buffer)
            };
            let (ok, plain) = open(&v.nonce, &v.aad, &v.ciphertext, &v.tag);
            assert_eq!(ok, Ok(()));
            assert_eq!(plain, v.plaintext);

            let mut tag = v.tag;
            tag[0] ^= 1;
            let mut nonce = v.nonce;
            nonce[11] ^= 1;
            let mut aad = v.aad.clone();
            aad.push(7);
            let mut body = v.ciphertext.clone();
            body[0] ^= 1;
            for (result, buffer) in [
                open(&v.nonce, &v.aad, &v.ciphertext, &tag),
                open(&nonce, &v.aad, &v.ciphertext, &v.tag),
                open(&v.nonce, &aad, &v.ciphertext, &v.tag),
                open(&v.nonce, &v.aad, &body, &v.tag),
            ] {
                assert_eq!(result, Err(Error::Authentication));
                assert!(
                    buffer.iter().all(|&b| b == 0),
                    "plaintext escaped a failed opening"
                );
            }
        }
    }
}

/// Nonce-misuse resistance: sealing two different messages under one nonce
/// leaves both openable, and the tags differ, where GCM would leak the XOR of
/// the plaintexts. The same message under the same nonce is deterministic.
#[test]
fn gcm_siv_survives_nonce_reuse() {
    let cipher = Aes256GcmSiv::new(&[9; 32]);
    let nonce = [3; 12];
    let seal = |message: &[u8]| {
        let mut buffer = message.to_vec();
        let tag = cipher
            .encrypt_in_place_detached(&nonce, b"aad", &mut buffer)
            .unwrap();
        (buffer, tag)
    };
    let (c1, t1) = seal(b"first message of the pair");
    let (c2, t2) = seal(b"other message of the pair");
    assert_ne!(t1, t2);
    assert_ne!(
        c1.iter().zip(&c2).map(|(a, b)| a ^ b).collect::<Vec<_>>(),
        {
            b"first message of the pair"
                .iter()
                .zip(b"other message of the pair")
                .map(|(a, b)| a ^ b)
                .collect::<Vec<_>>()
        }
    );
    assert_eq!(seal(b"first message of the pair"), (c1.clone(), t1));
    for (mut body, tag, message) in [
        (c1, t1, &b"first message of the pair"[..]),
        (c2, t2, &b"other message of the pair"[..]),
    ] {
        cipher
            .decrypt_in_place_detached(&nonce, b"aad", &mut body, &tag)
            .unwrap();
        assert_eq!(body, message);
    }
}

/// A path the processor lacks is refused by name, and the portable path is
/// always there.
#[test]
fn an_unavailable_path_is_refused_and_portable_never_is() {
    assert!(Aes256Gcm::with_backend(&[0; 32], Backend::Portable).is_ok());
    assert!(Aes256GcmSiv::with_backend(&[0; 32], Backend::Portable).is_ok());
    for backend in [Backend::X86Aesni, Backend::X86Vaes, Backend::Aarch64Aes] {
        let available = backend.is_available();
        assert_eq!(
            Aes256Gcm::with_backend(&[0; 32], backend).is_ok(),
            available
        );
        assert_eq!(
            Aes256GcmSiv::with_backend(&[0; 32], backend).is_ok(),
            available
        );
    }
}

/// `PURRDF_REQUIRE_SIMD_PATHS` names the paths a job's processor must run; a
/// detection that silently fails would otherwise leave only the portable path
/// and every other test would still pass.
#[test]
fn every_required_path_is_available() {
    use purrdf_hash::dispatch::{assert_required_available, host_advertises};
    assert_required_available::<Backend>("aes", |backend| match backend {
        Backend::Portable => true,
        Backend::X86Aesni => {
            cfg!(target_arch = "x86_64")
                && host_advertises(&["aes", "pclmulqdq", "ssse3", "sse4_1"])
        }
        Backend::X86Vaes => {
            cfg!(target_arch = "x86_64")
                && host_advertises(&[
                    "aes",
                    "pclmulqdq",
                    "ssse3",
                    "sse4_1",
                    "vaes",
                    "vpclmulqdq",
                    "avx2",
                ])
        }
        Backend::Aarch64Aes => cfg!(target_arch = "aarch64") && host_advertises(&["aes", "pmull"]),
        _ => false,
    });
}
