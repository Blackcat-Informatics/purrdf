<!--
SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
-->

<p align="center">
  <a href="https://github.com/Blackcat-Informatics/purrdf">
    <img src="https://raw.githubusercontent.com/Blackcat-Informatics/purrdf/main/docs/purrdf-logo.svg" alt="PurRDF logo" width="120" height="120">
  </a>
</p>

# `purrdf-aes` — Native AES-256 authenticated encryption

[![crates.io](https://img.shields.io/crates/v/purrdf-aes.svg)](https://crates.io/crates/purrdf-aes)
[![docs.rs](https://docs.rs/purrdf-aes/badge.svg)](https://docs.rs/purrdf-aes)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0%20OR%20MulanPSL--2.0-blue.svg)](https://github.com/Blackcat-Informatics/purrdf/blob/main/LICENSE-MIT)
[![Repository](https://img.shields.io/badge/repo-Blackcat--Informatics%2Fpurrdf-181717.svg)](https://github.com/Blackcat-Informatics/purrdf)

`purrdf-aes` is the PurRDF toolkit's one AES. It provides AES-256-GCM
(NIST SP 800-38D) and AES-256-GCM-SIV (RFC 8452), each with a 96-bit nonce and a
128-bit tag. The GTS COSE_Encrypt0 envelope, the recipient key wrap and the
sealed frames of GTS version 2 encrypt through it. Its runtime dependencies are
`purrdf-hash` (the execution-path family and secret wiping), `purrdf-ed25519`
(the one constant-time comparison, which checks the tag) and `thin-rust-error`
(error inspection). It builds for
`wasm32-unknown-unknown` and uses no threads, clock, filesystem or entropy:
keys and nonces are caller-supplied.

## Usage

```rust
use purrdf_aes::{Aes256Gcm, Aes256GcmSiv, Error};

let key = [7u8; 32];
let nonce = [1u8; 12];

let gcm = Aes256Gcm::new(&key);
let mut buffer = b"attack at dawn".to_vec();
let tag = gcm.encrypt_in_place_detached(&nonce, b"header", &mut buffer).unwrap();
gcm.decrypt_in_place_detached(&nonce, b"header", &mut buffer, &tag).unwrap();
assert_eq!(buffer, b"attack at dawn");

// A forged tag is refused and leaves no plaintext behind.
let mut sealed = b"attack at dawn".to_vec();
let mut tag = gcm.encrypt_in_place_detached(&nonce, b"header", &mut sealed).unwrap();
tag[0] ^= 1;
assert_eq!(
    gcm.decrypt_in_place_detached(&nonce, b"header", &mut sealed, &tag),
    Err(Error::Authentication)
);
assert!(sealed.iter().all(|&byte| byte == 0));

// GCM-SIV survives a repeated nonce: only identical messages disclose that.
let siv = Aes256GcmSiv::new(&key);
let mut a = b"first".to_vec();
let mut b = b"other".to_vec();
let (ta, tb) = (
    siv.encrypt_in_place_detached(&nonce, &[], &mut a).unwrap(),
    siv.encrypt_in_place_detached(&nonce, &[], &mut b).unwrap(),
);
assert_ne!(ta, tb);
```

A cipher value holds the expanded key (and, for GCM, the hash key); build it
once per key. A failed opening returns `Error::Authentication` and zeroes the
buffer. Plaintext longer than `P_MAX`, or associated data longer than `A_MAX`,
is refused with `Error::Length`.

## Execution paths

The path is chosen once per process from the processor, widest first, and
`Aes256Gcm::with_backend` pins another one for measurement or testing. Every
path computes the same bytes.

| Path | Needs | Runs |
|---|---|---|
| `x86-vaes` | `aes`, `pclmulqdq`, `vaes`, `vpclmulqdq`, `avx2` | two blocks per vector register, sixteen blocks in flight |
| `x86-aesni` | `aes`, `pclmulqdq`, `ssse3`, `sse4.1` | eight blocks in flight, one aggregated reduction per eight |
| `aarch64-aes` | Armv8 `aes` and `pmull` | the same shape on NEON |
| `portable` | nothing | bit-sliced AES and integer carry-less multiply, safe Rust; the only path on `wasm32` |

GHASH and POLYVAL are one kernel: GHASH is POLYVAL on byte-reversed blocks under
the key `mulX(reverse(H))` (RFC 8452 appendix A). Both multiply by precomputed
powers of the hash key and reduce once per group of blocks, with a Montgomery
reduction in two 64-bit steps.

## Side channels

No path branches on, or indexes memory by, the key, the nonce, the data or an
intermediate value:

- **portable.** The S-box is the 113-gate Boyar and Peralta Boolean circuit on
  bit planes, so every operation is a bitwise instruction on whole words.
  `ShiftRows` and `MixColumns` are masks and shifts. The carry-less multiply is
  four residue-class integer multiplications with a mask that discards carries.
  The key schedule runs the same circuit.
- **AES-NI, VAES, Armv8.** `AESENC`, `AESE`, `PCLMULQDQ`, `VPCLMULQDQ` and
  `PMULL` have data-independent timing; the kernels contain no secret-indexed
  load and no secret branch.
- **Lengths are public.** The tag is compared by reading every byte.

The round keys and hash-key powers a cipher value holds are overwritten when it
is dropped, and so are the per-nonce GCM-SIV keys of the portable and Arm paths.
The x86 GCM-SIV kernels derive those per-nonce keys in registers and on the
stack, and every path leaves register and stack copies the crate does not
overwrite. The crate does not claim protection against fault injection or power
analysis.

## Verification

- **NIST CAVP** `gcmEncryptExtIV256`: every AES-256 case with a 96-bit nonce,
  sealed and opened on every path (`tests/known_answers.rs`).
- **RFC 8452 appendix C**: the AES-256-GCM-SIV vectors and the counter-wrap
  cases, on every path.
- **FIPS 197**: the AES-256 example block on every path; the circuit S-box
  against the field definition for all 256 bytes; the bit-sliced `ShiftRows` and
  `MixColumns` against their byte definitions.
- **GHASH and POLYVAL**: the carry-less reduction against bit-serial definitions
  written from SP 800-38D and RFC 8452 over random operands.
- **Path equivalence**: a property test seals and opens random keys, nonces,
  associated data and lengths up to 900 bytes on every available path and
  compares each with the portable path.
- **Refusals**: a flipped tag, nonce, associated-data or ciphertext bit is
  refused on every path and leaves a zeroed buffer, each beside the untouched
  neighbour that opens; GCM-SIV survives a reused nonce.

`PURRDF_REQUIRE_SIMD_PATHS` (family `aes`) turns "every path this host should
run" into a checked claim; see `purrdf_hash::dispatch`.

`cargo bench -p purrdf-aes` times sealing and opening on each path at 64 B,
1 KiB, 64 KiB and 1 MiB, and one frame from a fresh key.

## License

MIT OR Apache-2.0 OR MulanPSL-2.0.
