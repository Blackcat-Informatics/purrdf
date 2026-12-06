<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing `purrdf-ed25519`

Guidance for sign and verify throughput. The [README](README.md) states the
strictness and side-channel contract.

## Automatic

- **Precomputed base-point tables.** Signing's fixed-base multiplication reads a
  32 by 8 table of multiples of the base point, and verification reads a table
  of odd multiples of the base point. Both are built once per process, on first
  use, and kept for its lifetime. Verification also builds the key's odd
  multiples on each call.
- **Variable-time verification.** Verification handles only public data, so it
  uses a variable-time double-scalar multiplication. Signing is constant time
  (masked table selection), so the secret path pays for its safety, and the
  public path does not.
- **Decoded key held in the type.** `VerifyingKey` stores the decoded curve
  point beside its bytes, and `SigningKey` stores the expanded scalar, nonce
  prefix and its public key.
- **Deterministic signing.** No randomness, clock or threads are read; the crate
  forbids unsafe code and builds for `wasm32-unknown-unknown`.

## Opt-in

The crate has no options. The choice is which entry point and how long to keep
a key value.

| Need | Call |
|---|---|
| Sign many messages | keep one `SigningKey`; call `sign` |
| Verify many messages under one key | keep one `VerifyingKey`; call `verify_strict` (`verify` is the same function) |
| Verify with raw key bytes | `VerifyingKey::verify_encoded_strict(&public_key_bytes, message, &signature)` (decodes the key on every call and reports a typed `EncodedVerificationError`) |

```rust,ignore
use purrdf_ed25519::{Signature, SigningKey, VerifyingKey};

let signer = SigningKey::from_bytes(&seed);      // expands the seed once
let verifier = signer.verifying_key();           // already decoded
let sig: Signature = signer.sign(message);
verifier.verify_strict(message, &sig)?;
```

## Maximum throughput

- **Construct keys once.** `SigningKey::from_bytes` hashes the seed with SHA-512
  and runs a base-point multiplication; `VerifyingKey::from_bytes` decompresses
  a curve point. Doing either per message repeats that work. A GTS-shaped batch
  (64 signatures by four keys, a few hundred bytes each) is what `benches/ed25519.rs`
  measures; group messages by key and reuse the key values.
- **Prefer `verify_strict` on a held `VerifyingKey`** to `verify_encoded_strict`
  when the same key signs many messages.
- **Message length.** For long messages SHA-512 over the message dominates, so
  cost scales with length beyond the fixed curve work; the bench covers 0, 128,
  4 KiB and 64 KiB.
- **Parallelism.** The crate has no batch API and uses no threads. Keys and
  signatures are plain values, so a caller can verify independent signatures on
  separate threads; the crate does not do this for you.

## Minimum memory

Memory is a few hundred bytes per key and 64 bytes per signature
(`SECRET_KEY_LENGTH`, `PUBLIC_KEY_LENGTH` and `SIGNATURE_LENGTH` are 32, 32 and
64 bytes on the wire; a `VerifyingKey` also holds the decoded point, and a
`SigningKey` the expanded scalar, prefix and public key). The first key
expansion or signature in a process builds the shared fixed-base table: 256
cached points of four
five-limb field elements, about 40 KiB by those type sizes, held until the
process ends. There is no streaming or digest-only mode: the message is
passed as one slice, and the whole message must be in memory when signing or
verifying (pure Ed25519 signs the message itself, not a pre-hash).

## Trade-offs

- Holding a `VerifyingKey` costs the decoded point in exchange for skipping
  decompression on every verify.
- Strictness is not optional: there is one verification rule, and no faster
  cofactored or batch variant.
- A `SigningKey` zeroizes on drop, so keep one alive for the signing session
  rather than recreating it, but do not retain it longer than needed.

The repository holds no recorded Ed25519 timing figures; `benches/ed25519.rs`
reports sign and verify across message sizes, key expansion, key decoding and
the batch.
