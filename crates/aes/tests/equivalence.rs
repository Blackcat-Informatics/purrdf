// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Every execution path computes the bytes the portable path computes.

use purrdf_aes::{Aes256Gcm, Aes256GcmSiv, Backend};
use purrdf_hash::Backend as _;
use purrdf_testkit::prop::prelude::*;

fn array<const N: usize>(bytes: &[u8]) -> [u8; N] {
    core::array::from_fn(|i| bytes[i])
}

prop_test! {
    /// Keys, nonces, associated data and message lengths are drawn across the
    /// kernel's block-count boundaries (zero, partial, one chunk, many chunks,
    /// and the wide path's pair boundaries). A hardware kernel that mishandles a
    /// tail, a counter or an aggregated power fails against the portable path,
    /// which is itself pinned to the published vectors.
    #[test]
    fn gcm_paths_agree_with_portable(
        key in prop::collection::vec(any::<u8>(), 32),
        nonce in prop::collection::vec(any::<u8>(), 12),
        aad in prop::collection::vec(any::<u8>(), 0..70),
        message in prop::collection::vec(any::<u8>(), 0..900),
    ) {
        let (key, nonce) = (array::<32>(&key), array::<12>(&nonce));
        let reference = Aes256Gcm::with_backend(&key, Backend::Portable).unwrap();
        let mut want = message.clone();
        let want_tag = reference.encrypt_in_place_detached(&nonce, &aad, &mut want).unwrap();
        for backend in Backend::all_available() {
            let cipher = Aes256Gcm::with_backend(&key, backend).unwrap();
            let mut got = message.clone();
            let tag = cipher.encrypt_in_place_detached(&nonce, &aad, &mut got).unwrap();
            prop_assert_eq!(&got, &want);
            prop_assert_eq!(tag, want_tag);
            cipher.decrypt_in_place_detached(&nonce, &aad, &mut got, &tag).unwrap();
            prop_assert_eq!(&got, &message);
        }
    }

    /// The same for GCM-SIV, whose derived keys and POLYVAL powers are rebuilt
    /// per nonce on each path.
    #[test]
    fn gcm_siv_paths_agree_with_portable(
        key in prop::collection::vec(any::<u8>(), 32),
        nonce in prop::collection::vec(any::<u8>(), 12),
        aad in prop::collection::vec(any::<u8>(), 0..70),
        message in prop::collection::vec(any::<u8>(), 0..900),
    ) {
        let (key, nonce) = (array::<32>(&key), array::<12>(&nonce));
        let reference = Aes256GcmSiv::with_backend(&key, Backend::Portable).unwrap();
        let mut want = message.clone();
        let want_tag = reference.encrypt_in_place_detached(&nonce, &aad, &mut want).unwrap();
        for backend in Backend::all_available() {
            let cipher = Aes256GcmSiv::with_backend(&key, backend).unwrap();
            let mut got = message.clone();
            let tag = cipher.encrypt_in_place_detached(&nonce, &aad, &mut got).unwrap();
            prop_assert_eq!(&got, &want);
            prop_assert_eq!(tag, want_tag);
            cipher.decrypt_in_place_detached(&nonce, &aad, &mut got, &tag).unwrap();
            prop_assert_eq!(&got, &message);
        }
    }
}

/// The short-frame kernel takes up to four blocks of associated data and four
/// of text, and its group sizes change at every block boundary and at the
/// hand-over to the general kernel; every length pair from empty to past that
/// hand-over is compared against the portable path, for both ciphers.
#[test]
fn every_short_frame_length_pair_agrees_with_portable() {
    let key = [0x61u8; 32];
    let nonce = [0x17u8; 12];
    let bytes: Vec<u8> = (0..=255u8).cycle().take(96).collect();
    let gcm_reference = Aes256Gcm::with_backend(&key, Backend::Portable).unwrap();
    let siv_reference = Aes256GcmSiv::with_backend(&key, Backend::Portable).unwrap();
    for backend in Backend::all_available() {
        let gcm = Aes256Gcm::with_backend(&key, backend).unwrap();
        let siv = Aes256GcmSiv::with_backend(&key, backend).unwrap();
        for aad_len in 0..=80 {
            for len in 0..=80 {
                let (aad, message) = (&bytes[..aad_len], &bytes[16..16 + len]);
                let mut want = message.to_vec();
                let want_tag = gcm_reference
                    .encrypt_in_place_detached(&nonce, aad, &mut want)
                    .unwrap();
                let mut got = message.to_vec();
                let tag = gcm
                    .encrypt_in_place_detached(&nonce, aad, &mut got)
                    .unwrap();
                assert_eq!((&got, tag), (&want, want_tag), "gcm {aad_len}/{len}");
                gcm.decrypt_in_place_detached(&nonce, aad, &mut got, &tag)
                    .unwrap();
                assert_eq!(got, message, "gcm open {aad_len}/{len}");

                let mut want = message.to_vec();
                let want_tag = siv_reference
                    .encrypt_in_place_detached(&nonce, aad, &mut want)
                    .unwrap();
                let mut got = message.to_vec();
                let tag = siv
                    .encrypt_in_place_detached(&nonce, aad, &mut got)
                    .unwrap();
                assert_eq!((&got, tag), (&want, want_tag), "siv {aad_len}/{len}");
                siv.decrypt_in_place_detached(&nonce, aad, &mut got, &tag)
                    .unwrap();
                assert_eq!(got, message, "siv open {aad_len}/{len}");
            }
        }
    }
}
