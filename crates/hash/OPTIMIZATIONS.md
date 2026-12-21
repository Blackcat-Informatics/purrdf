<!-- SPDX-License-Identifier: CC-BY-4.0 -->
# Optimizing with `purrdf-hash`

Background and the algorithm list are in the [crate README](README.md). This
page covers how to get throughput or a small footprint from the digests and the
fixed-key table hasher.

## Automatic

- **Runtime ISA dispatch.** BLAKE3, SHA-1, SHA-2 and CRC-32 choose a hardware
  path by run-time CPU detection (BLAKE3: SSE2, SSSE3, AVX2, AVX-512 on x86;
  NEON on `AArch64`; SIMD128 on WebAssembly when enabled; portable otherwise). Every
  path produces identical bytes, so no caller action and no output change.
- **Short-input BLAKE3.** On x86, hashes through 1 KiB use a scalar ARX path
  that the README reports faster than within-block SIMD for that size.
- **Zero allocation.** The hashing paths allocate nothing. The BLAKE3 streaming
  state is fixed size: an input buffer plus 54 pending 32-byte chaining values.
- **Hex decoding.** The variable-length readers validate the input in blocks
  of 16 digits and stop at the first bad block. A failed read allocates
  nothing and leaves caller storage untouched. Valid input gets a second
  pass that packs the checked digit pairs directly into the destination.
  An owned result allocates only its decoded bytes.
- **Checked word identities.** `word_id::decode` hashes each word while
  scanning its lowercase letters, then compares all the bytes against the
  dictionary candidate. It stops hashing at the maximum word length while
  still reporting any syntax error in that word. It keeps only the indices
  on the stack and packs each pair of 12-bit indices into three bytes.
  Padding and check errors recover their offsets from the final word lengths.
- **Word rendering.** Prefixes extract only the digest groups needed for
  the requested words. A buffer of at least `word_id::MAX_ENCODED_LEN` bytes
  fits every spelling, so encoding skips the dictionary lookups for sizing.
  For smaller buffers and owned strings, the encoder sums dictionary byte
  lengths from the offset table while computing the check word. A short
  buffer stays unchanged. Rendering and lookup work directly with word
  bytes. Owned output validates the complete UTF-8 string once and uses
  the same allocation for the result.
- **Multiset accounting.** `Multiset256` checks the population before updating
  the sum as four little-endian 64-bit words with carry or borrow. Its
  `accounting_check` uses the 1 KiB BLAKE3 record buffer for a framed domain
  followed by a 16-byte population and a 32-byte sum.
- **Large updates avoid copies.** A large `update` consumes the largest
  complete aligned subtree directly from the caller's slice.
- **Fixed-key table hasher.** `fixed::FixedHasher` and `fixed::FixedState`
  use folded multiplies, or an AES accumulator when the build enables AES, with
  separate short-slice, 17 to 32 byte, and four-lane long-slice paths. No
  per-process seeding, so results repeat across runs of one build.
- **SHAKE output.** The reader writes complete 64-bit lanes directly in
  little-endian order. For partial lanes it extracts just the requested
  bytes. A SHAKE reader keeps its position across calls
  and permutes only when a read needs the next block. It needs no output
  buffer of its own.
- **Portable paths.** MD5, SHA-3 and SHAKE use the same code on all targets.

## Opt-in

- **Shared hasher type.** Build maps with the fixed-key state instead of the
  std default:

  ```rust
  use std::collections::HashMap;
  use purrdf_hash::fixed::FixedState;

  let mut map: HashMap<&str, u32, FixedState> = HashMap::with_hasher(FixedState::new());
  map.insert("http://example.org/p", 1);
  ```

  The value is a property of the build; never persist it or use it as a
  content address. It does not resist chosen-collision inputs.
- **Caller-scheduled BLAKE3 parallelism.** The crate creates no threads.
  Implement `blake3::Join` (a `join(left, right)` that runs both closures) and
  call `blake3::hash_with_join(data, minimum_parallel_bytes, &join)`.
  Below the threshold, and below two chunks, it runs the ordinary SIMD path.
  A sequential `Join` is valid on threadless hosts. Bytes never change.
- **Many short messages at once.** `blake3::hash_batch(inputs, out)`,
  `blake3::keyed_hash_batch(key, inputs, out)` and
  `blake3::DeriveKeyContext::derive_batch` hash independent messages across the
  available vector lanes, in input order, into caller-owned output slots. Each
  message is at most `blake3::MAX_BATCH_MESSAGE` (four chunks, 4 KiB); a longer
  message or a slot-count mismatch is a `BatchError`. `DeriveKeyContext::new`
  hashes the context string once, so reuse it rather than deriving per call.
- **Smaller streaming state.** `blake3::RecordHasher` (1 KiB buffer) instead
  of `blake3::Hasher` (16 KiB buffer) for short framed identities.
- **Explicit buffer size.** `blake3::Streaming<BUFFER>` exposes the buffer as a
  const parameter; `Hasher` and `RecordHasher` are aliases of it.
- **Subtree building blocks.** `blake3::subtree_chaining_value`,
  `merge_subtrees_non_root`, `merge_subtrees_root` and `left_subtree_len` let a
  caller hash independent aligned ranges separately and merge them.
  A `DeriveKeyContext` provides the same operations for a single
  derivation domain. Keep the absolute offset of each range and use
  the root operation only at the top of the tree.
- **Order-independent accounting.** Use `multiset::Multiset256` for incremental
  drift checks over independently established members. Distinct multisets
  can share a sum and population. For a row-set identity, supply sorted
  member digests to `multiset::sorted_fingerprint`.
- **Forcing a backend** (`backend::Blake3Backend`, `with_backend` on the SHA
  hashers) exists for tests and measurement, not production tuning.

## Maximum throughput

- Hash large inputs in one `blake3::hash` call or with large `update` slices.
  Many tiny `update` calls are batched into the 16 KiB buffer, so they work,
  but a single large slice skips that copy.
- Keep a hasher and call `reset()` between records. Reset changes counters and
  lengths without clearing storage.
- For inputs of several MiB or more, use `hash_with_join` with the caller's
  pool; set `minimum_parallel_bytes` to a size that amortizes scheduling.
- Choose the table hasher (`FixedState`) for in-memory maps keyed by strings or
  integers.
- Choose BLAKE3 over SHA-2 or SHA-3 where the protocol allows; it has the
  widest vector paths here.

## Minimum memory

- Stream with `Hasher`, `RecordHasher` or the SHA/MD5 `update` and `finalize`;
  nothing buffers the whole message.
- `RecordHasher` has the smaller initialization and stack cost.
- Use `hex::decode_to_slice` or `hex::decode_canonical_to_slice` to reuse
  a buffer. For a 32-byte digest, `hex::decode_32` and
  `hex::decode_32_canonical` return a fixed array.
- Use `word_id::decode_batch` to consume checked references in order without
  collecting them. For rendering, reuse one `word_id::MAX_ENCODED_LEN` byte
  buffer across calls to `word_id::Reference::encode`.
- For extended output use `finalize_xof()` and `OutputReader::fill` in chunks
  rather than one large output slice.
- `finalize()` is a snapshot, so a prefix digest never needs a copy of the state
  beyond a `Clone` of the hasher.

## Trade-offs

- A larger BLAKE3 buffer lets small writes fill sixteen chunk lanes, at the
  cost of 16 KiB state versus 1 KiB. Digest bytes are the same either way.
- `hash_with_join` trades CPU cores and scheduling overhead for latency on large
  inputs, and does nothing for small ones.
- `FixedState` is fast and deterministic within a build, but its value varies
  across builds, so it can never be a stored or transmitted identity.
