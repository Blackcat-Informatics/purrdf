<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing `purrdf-aes`

Guidance for AES-256-GCM and AES-256-GCM-SIV throughput and latency. The
[README](README.md) states the contract and the side-channel posture.

## Automatic

- **Path selection.** The first constructor call asks the processor once and
  caches the widest path it can run: VAES with `vpclmulqdq` on 256-bit vectors,
  else AES-NI with `pclmulqdq`, else the Armv8 AES and PMULL path, else the
  portable bit-sliced path. Every path computes identical bytes.
- **Fused kernels.** On x86-64 a whole GCM message is one kernel: the round keys
  and hash-key powers load once, the mask `E(J0)` runs beside the data, and the
  tag is finished in registers. A GCM-SIV message likewise runs the hash, the
  tag block and the counter-mode pass in one kernel, and the per-nonce key
  derivation (six AES blocks, the hash-key powers and the key expansion) keeps
  its blocks in registers. Building a block from bytes and loading it as a
  vector defeats store forwarding, so these kernels build counter and nonce
  blocks from words.
- **Interleaving.** Eight counter blocks are in flight on the 128-bit path and
  sixteen on the VAES path, so the AES latency is hidden. GHASH and POLYVAL sum
  the products of eight blocks against precomputed powers of the hash key and
  reduce once per group.
- **Short messages hash as one group.** GCM-SIV messages of up to eight blocks
  (associated data, plaintext and the length block together) take one
  reduction.
- **Lazy powers.** A key stores `h` to `h^4`. A hash over more than four blocks
  derives `h^5` to `h^8` in registers, so a key used for one short frame does
  not pay for them. The portable path stores only `h`.
- **Aligned keys.** The round keys and hash-key powers sit on 16-byte
  boundaries, so whole-vector loads never straddle a cache line. A short
  message loads keys where it uses them and holds none across the kernel's
  calls, and folds the length block, the last partial blocks and the text tail
  into one reduction when the text has no whole block.
- **Key expansion** uses `aesenclast` on a broadcast word instead of
  `aeskeygenassist`, which is microcoded and slow on current processors.
- **Compact portable schedule.** The bit-sliced round keys are sixteen bits per
  plane, replicated when applied, so a key value is about 250 bytes on every
  path.
- **No allocation, no threads.** Encryption is in place. The crate allocates
  nothing, reads no clock or randomness, and builds for
  `wasm32-unknown-unknown`, where only the portable path exists.

## Opt-in

| Need | Call |
|---|---|
| Many frames under one key | keep one `Aes256Gcm`; call `encrypt_in_place_detached` |
| Many GCM-SIV frames under one key | keep one `Aes256GcmSiv`; each nonce derives its keys |
| Measure or test one path | `Aes256Gcm::with_backend(&key, Backend::X86Aesni)` (refuses a path the processor cannot run with `BackendUnavailable`) |
| See what a process runs | `Backend::selected()` |

```rust,ignore
use purrdf_aes::Aes256Gcm;

let cipher = Aes256Gcm::new(&key);               // expands the key once
let tag = cipher.encrypt_in_place_detached(&nonce, aad, &mut frame)?;
cipher.decrypt_in_place_detached(&nonce, aad, &mut frame, &tag)?;
```

## Maximum throughput

- **Hold the cipher.** `Aes256Gcm::new` expands the key, encrypts the zero
  block and derives the hash-key powers; doing that per frame costs about as
  much as sealing a short frame.
- **Seal and open in place** into the frame's own buffer; the crate copies
  nothing.
- **Prefer AES-256-GCM for bulk data.** It hashes the ciphertext in the same
  pass that encrypts it. GCM-SIV must hash the whole plaintext before it can
  derive the counter, so it makes two passes and is bounded by the slower one
  at large sizes.
- **Length.** The fixed cost (key load, `E(J0)`, one reduction) is a few
  nanoseconds; beyond about 100 bytes the cost is the per-block throughput.
- **Parallelism.** None inside the crate. A cipher is `Sync`; independent frames
  can be sealed on separate threads.

## Minimum memory

A key value holds the expanded round keys (240 bytes) and the hash-key powers
(128 bytes), about 400 bytes with the discriminant and vector alignment, overwritten on drop. A seal
or open needs no heap and a small fixed stack frame (the round keys and powers
as registers or spills). GCM-SIV derives a second 380-byte pair per call on the
stack. Buffers are processed in place.

## Trade-offs

- Constant-time behavior is by construction on the hardware paths (AES
  instructions, carry-less multiplication, no table lookups, no secret-dependent
  branches). The portable path is a bit-sliced circuit with no secret-dependent
  indexing or branching, and is about two orders of magnitude slower than the
  hardware paths; it exists for targets without the instructions and for
  WebAssembly.
- The 64-bit Arm path is compiled and lint-checked but has not been executed
  where the repository can run it; it is selected only when the processor
  reports the AES and PMULL features.
- Lengths of at most 4 blocks do not derive the upper powers; a hash input of
  five or more blocks derives them on each call (four carry-less products,
  nanoseconds).

## Measured and not adopted

- **A four-block hash group.** Reducing once per four blocks instead of eight
  on the 128-bit path costs 19 to 26 percent more cycles per call at 1 KiB in
  all three alternating runs, is mixed within noise at 256 bytes (two runs
  slower, one faster), and is 3 to 13 percent slower at 64 bytes (cycles per
  call from `perf stat` with the AES-NI path forced, load average about 40 to
  50). Groups stay at eight blocks, sixteen on the wide path.
- **The bit-reversed GHASH form with premultiplied key tables.** Its final
  reduction is one carry-less product where the Montgomery reduction used here
  takes two, a saving of about two instructions per group of eight or sixteen
  blocks, and each block still needs the same four carry-less products. The
  published factor over Karatsuba compares against a three-product multiply,
  which this kernel does not use. The saving is below the noise of the
  recorded measurements, so the layout is unchanged; it was not benched.
- **A shallower portable S-box.** A depth-3 circuit with 42 AND and 101 XOR
  gates replaces the 32 AND and 81 XOR gates, depth 16, used here. Bitsliced
  software pays per gate, not per level, so the shallower circuit has more gates
  to run; the portable path is unchanged.
- **One reduction for a whole short GCM frame.** Hashing the associated data,
  the text and the length block as one group serialises the hash behind the key
  stream and measured slower at every size tried.

## Recorded measurements

Host: AMD RYZEN AI MAX+ 395, 32 threads, with `aes`, `pclmulqdq`, `vaes`,
`vpclmulqdq`, `avx2` and `avx512f`; the VAES path was selected. Toolchain:
nightly (`cargo 1.102.0-nightly`), release profile with fat LTO and one codegen
unit. The host was shared and loaded (load average 15 to 50), so the figures
are the median of 100 samples from the repository's bench harness
(`benches/aes.rs` runs the same four groups); old and new were interleaved in
one process. The prior implementation was the RustCrypto `aes-gcm` 0.11.1 and
`aes-gcm-siv` 0.12.1 crates. Frames carry 41 bytes of associated data.

| Group | Size | Prior | `purrdf-aes` |
|---|---|---|---|
| GCM seal | 64 B | 27.8 ns | 35.9 ns |
| GCM seal | 1 KiB | 208 ns | 132 ns |
| GCM seal | 64 KiB | 11.9 µs | 6.5 µs |
| GCM seal | 1 MiB | 192 µs | 108 µs |
| GCM open | 64 B | 29.0 ns | 35.5 ns |
| GCM open | 1 KiB | 198 ns | 152 ns |
| GCM open | 64 KiB | 12.4 µs | 6.7 µs |
| GCM open | 1 MiB | 203 µs | 122 µs |
| GCM-SIV seal | 64 B | 105 ns | 94 ns |
| GCM-SIV seal | 1 KiB | 256 ns | 249 ns |
| GCM-SIV seal | 64 KiB | 11.7 µs | 10.7 µs |
| GCM-SIV seal | 1 MiB | 187 µs | 170 µs |
| fresh key, GCM | 64 B | 67 ns | 70 ns |
| fresh key, GCM | 1 KiB | 265 ns | 170 ns |
| fresh key, GCM-SIV | 64 B | 102 ns | 101 ns |
| fresh key, GCM-SIV | 1 KiB | 273 ns | 266 ns |

The loop above runs independent iterations, which lets a processor overlap
them. A dependent chain (each nonce is the previous tag) isolates latency. The
table is the best of 4000 interleaved rounds of 100 calls, old and new in one
process, on the same loaded host (load average 36 at the time):

| Size | GCM prior | GCM `purrdf-aes` | GCM-SIV prior | GCM-SIV `purrdf-aes` |
|---|---|---|---|---|
| 0 B | 29.9 ns | 31.7 ns | 88.3 ns | 89.1 ns |
| 16 B | 67.6 ns | 49.7 ns | 104.3 ns | 103.9 ns |
| 64 B | 59.2 ns | 54.0 ns | 104.1 ns | 112.7 ns |
| 256 B | 93.9 ns | 87.6 ns | 143.4 ns | 143.5 ns |

The same rounds with a fresh key per call (the constructor included) give GCM
78.8 ns against 63.1 ns at 0 B and 101.3 ns against 92.7 ns at 64 B; from 256 B
the new crate is ahead. Without a dependency chain, an empty GCM frame costs
about 29 ns against 17 ns for the prior crate, because the fixed work of
loading the keys and powers and finishing the tag is not hidden behind a
previous call. A GCM frame of one block or more is within the noise of the prior
crate, and every frame of 256 bytes or more is faster. The portable path
measures about 1.2 µs for 64 bytes and 700 µs for 64 KiB on this host.
