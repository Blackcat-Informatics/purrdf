<!-- SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca> -->
<!-- SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0 -->

# Implementation origins and verification data

The source is first-party code written from the specifications below. It
replaces the RustCrypto `aes`, `aes-gcm`, `aes-gcm-siv`, `ghash` and `polyval`
packages and their support closure, whose source was not copied.

## Specifications consulted

- FIPS 197 (AES), for the cipher, the key schedule and the example block.
- NIST SP 800-38D (GCM), for the mode, the counter increment, the length block
  and the plaintext and associated-data bounds.
- RFC 8452 (AES-GCM-SIV), for POLYVAL, the per-nonce key derivation, the tag
  construction, the counter wrap, and appendix A, which relates GHASH to POLYVAL.
- Boyar and Peralta, "A small depth-16 circuit for the AES S-box": the Boolean
  S-box circuit of the portable path, checked against the field definition for
  all 256 inputs.
- Intel, "Intel Carry-Less Multiplication Instruction and its Usage for
  Computing the GCM Mode", for aggregated multiplication by powers of the hash
  key. The Montgomery reduction is derived in the source.
- The BearSSL constant-time `ghash` design, for the carry-less multiply of
  64-bit words from integer multiplications with spaced operand bits.

## Verification data

`tests/vectors/gcm256.txt` holds the NIST CAVP `gcmEncryptExtIV256` AES-256
cases with a 96-bit nonce, and `tests/vectors/gcm_siv256.txt` the RFC 8452
appendix C AES-256 cases. Both were extracted from the published test files of
the former `aes-gcm` and `aes-gcm-siv` packages; they are recorded outcomes of
published vectors, not implementation source. The GTS fixtures that exercise
sealing and wrapping were not regenerated: the existing tests read them
unchanged.
