// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The x86-64 kernels: AES-NI for the block cipher and `pclmulqdq` for the
//! universal hash, with the VAES widening in [`Vaes`].
//!
//! # Safety argument
//!
//! Every kernel is a `#[target_feature]` function and is reachable only through
//! a method of [`Cpu`] or [`Vaes`]. A token has a private field and is built
//! only by its `detect`, which asks the processor for every feature the kernels
//! enable. Holding a token is therefore the proof that the instructions exist.
//! The one other `unsafe` operation is an unaligned vector load or store
//! through a reference to exactly sixteen (or thirty-two) bytes.
//!
//! # Shape
//!
//! Eight counter blocks are encrypted in flight, so the sixteen-cycle latency
//! of the AES instructions is hidden behind the other seven. The eight
//! ciphertext blocks are then multiplied by the eight precomputed powers of the
//! hash key and the products are summed before one Montgomery reduction, so the
//! reduction cost is paid per eight blocks instead of per block.

use core::arch::x86_64::{
    __m128i, __m256i, _mm_add_epi32, _mm_aesenc_si128, _mm_aesenclast_si128, _mm_and_si128,
    _mm_clmulepi64_si128, _mm_loadu_si128, _mm_or_si128, _mm_set_epi8, _mm_set_epi32,
    _mm_set_epi64x, _mm_set1_epi32, _mm_setzero_si128, _mm_shuffle_epi8, _mm_shuffle_epi32,
    _mm_slli_si128, _mm_srli_si128, _mm_storeu_si128, _mm_unpacklo_epi64, _mm_xor_si128,
    _mm256_add_epi32, _mm256_aesenc_epi128, _mm256_aesenclast_epi128, _mm256_broadcastsi128_si256,
    _mm256_castsi256_si128, _mm256_clmulepi64_epi128, _mm256_extracti128_si256, _mm256_loadu_si256,
    _mm256_set_m128i, _mm256_setzero_si256, _mm256_shuffle_epi8, _mm256_storeu_si256,
    _mm256_xor_si256, _mm256_zextsi128_si256,
};

use purrdf_hash::SecretArray;

use crate::soft::Counter;
use crate::{Block, NONCE_LEN, ROUND_KEY_BYTES};

/// Proof that the processor runs AES-NI, `pclmulqdq`, SSSE3 and SSE4.1.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Cpu(());

impl Cpu {
    pub(crate) fn detect() -> Option<Self> {
        (std::is_x86_feature_detected!("aes")
            && std::is_x86_feature_detected!("pclmulqdq")
            && std::is_x86_feature_detected!("ssse3")
            && std::is_x86_feature_detected!("sse4.1"))
        .then_some(Self(()))
    }
}

type Round = [__m128i; 15];

#[inline]
fn load(block: &Block) -> __m128i {
    // SAFETY: `block` refers to sixteen readable bytes and the load has no
    // alignment requirement; SSE2 is part of the x86-64 baseline.
    unsafe { _mm_loadu_si128(block.as_ptr().cast()) }
}

#[inline]
fn store(block: &mut Block, value: __m128i) {
    // SAFETY: `block` refers to sixteen writable bytes and the store has no
    // alignment requirement; SSE2 is part of the x86-64 baseline.
    unsafe { _mm_storeu_si128(block.as_mut_ptr().cast(), value) }
}

#[inline]
fn load_keys(bytes: &[u8; ROUND_KEY_BYTES]) -> Round {
    let blocks = bytes.as_chunks::<16>().0;
    core::array::from_fn(|i| load(&blocks[i]))
}

/// Shuffle control that reverses all sixteen bytes.
#[inline]
#[target_feature(enable = "ssse3")]
fn reverse_mask() -> __m128i {
    _mm_set_epi8(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15)
}

// ---- key expansion -------------------------------------------------------

/// Prefix-xor of the four words, then the broadcast assist word.
#[inline]
#[target_feature(enable = "sse2")]
fn fold(previous: __m128i, assist: __m128i) -> __m128i {
    let t = _mm_xor_si128(previous, _mm_slli_si128::<4>(previous));
    let t = _mm_xor_si128(t, _mm_slli_si128::<8>(t));
    _mm_xor_si128(t, assist)
}

#[target_feature(enable = "aes,ssse3,sse2")]
fn expand_key(key: &[u8; 32], out: &mut [u8; ROUND_KEY_BYTES]) {
    let (halves, _) = key.as_chunks::<16>();
    expand_halves(load(&halves[0]), load(&halves[1]), out);
}

/// The key expansion of a key held as two vectors.
#[inline]
#[target_feature(enable = "aes,ssse3,sse2")]
fn expand_halves(low: __m128i, high: __m128i, out: &mut [u8; ROUND_KEY_BYTES]) {
    for (slot, key) in out
        .as_chunks_mut::<16>()
        .0
        .iter_mut()
        .zip(round_keys(low, high))
    {
        store(slot, key);
    }
}

/// The round keys of a key held as two vectors.
#[inline]
#[target_feature(enable = "aes,ssse3,sse2")]
fn round_keys(low: __m128i, high: __m128i) -> Round {
    let mut rk = [_mm_setzero_si128(); 15];
    rk[0] = low;
    rk[1] = high;
    // Round key `2 i` follows from `2 i - 2` and the rotated, substituted last
    // word of `2 i - 1`; key `2 i + 1` from `2 i - 1` and the substituted last
    // word of `2 i`. The last even key (14) has no odd successor.
    //
    // `aesenclast` on a vector whose four words are equal is `SubBytes` plus the
    // round constant (`ShiftRows` permutes identical columns), which is what
    // `aeskeygenassist` computes but without its long microcoded latency.
    let rotate = _mm_set_epi8(
        12, 15, 14, 13, 12, 15, 14, 13, 12, 15, 14, 13, 12, 15, 14, 13,
    );
    macro_rules! even {
        ($i:literal, $rcon:literal) => {
            rk[2 * $i] = fold(
                rk[2 * $i - 2],
                _mm_aesenclast_si128(
                    _mm_shuffle_epi8(rk[2 * $i - 1], rotate),
                    _mm_set1_epi32($rcon),
                ),
            );
        };
    }
    macro_rules! odd {
        ($i:literal) => {
            rk[2 * $i + 1] = fold(
                rk[2 * $i - 1],
                _mm_aesenclast_si128(_mm_shuffle_epi32::<0xff>(rk[2 * $i]), _mm_setzero_si128()),
            );
        };
    }
    even!(1, 0x01);
    odd!(1);
    even!(2, 0x02);
    odd!(2);
    even!(3, 0x04);
    odd!(3);
    even!(4, 0x08);
    odd!(4);
    even!(5, 0x10);
    odd!(5);
    even!(6, 0x20);
    odd!(6);
    even!(7, 0x40);
    rk
}

// ---- the block cipher ----------------------------------------------------

#[inline]
#[target_feature(enable = "aes,sse2")]
fn aes_n<const N: usize>(rk: &Round, mut blocks: [__m128i; N]) -> [__m128i; N] {
    for block in &mut blocks {
        *block = _mm_xor_si128(*block, rk[0]);
    }
    for key in &rk[1..14] {
        for block in &mut blocks {
            *block = _mm_aesenc_si128(*block, *key);
        }
    }
    for block in &mut blocks {
        *block = _mm_aesenclast_si128(*block, rk[14]);
    }
    blocks
}

/// One block through the cipher, reading each round key at its use so the load
/// folds into the instruction and a short message holds no key in a register.
#[inline]
#[target_feature(enable = "aes,sse2")]
fn aes_one(bytes: &[u8; ROUND_KEY_BYTES], block: __m128i) -> __m128i {
    let keys = bytes.as_chunks::<16>().0;
    let mut block = _mm_xor_si128(block, load(&keys[0]));
    for key in &keys[1..14] {
        block = _mm_aesenc_si128(block, load(key));
    }
    _mm_aesenclast_si128(block, load(&keys[14]))
}

// ---- the universal hash --------------------------------------------------

/// The unreduced sum of products: low, high and middle carry-less terms.
#[derive(Clone, Copy)]
struct Product {
    low: __m128i,
    high: __m128i,
    middle: __m128i,
}

impl Product {
    #[inline]
    #[target_feature(enable = "sse2")]
    fn zero() -> Self {
        let z = _mm_setzero_si128();
        Self {
            low: z,
            high: z,
            middle: z,
        }
    }

    #[inline]
    #[target_feature(enable = "pclmulqdq,sse2")]
    fn add(&mut self, x: __m128i, h: __m128i) {
        self.low = _mm_xor_si128(self.low, _mm_clmulepi64_si128::<0x00>(x, h));
        self.high = _mm_xor_si128(self.high, _mm_clmulepi64_si128::<0x11>(x, h));
        let cross = _mm_xor_si128(
            _mm_clmulepi64_si128::<0x01>(x, h),
            _mm_clmulepi64_si128::<0x10>(x, h),
        );
        self.middle = _mm_xor_si128(self.middle, cross);
    }

    /// The Montgomery reduction by `x^128` of the 256-bit sum: two 64-bit steps,
    /// each cancelling the lowest word with a multiple of the field polynomial
    /// (whose low word is one) and so folding it into the words above.
    #[inline]
    #[target_feature(enable = "pclmulqdq,sse2")]
    fn reduce(self) -> __m128i {
        let constant = _mm_set_epi64x(0, 0xC200_0000_0000_0000_u64 as i64);
        let low = _mm_xor_si128(self.low, _mm_slli_si128::<8>(self.middle));
        let high = _mm_xor_si128(self.high, _mm_srli_si128::<8>(self.middle));
        let a = _mm_clmulepi64_si128::<0x00>(low, constant);
        let next = _mm_xor_si128(
            _mm_xor_si128(_mm_shuffle_epi32::<0x4e>(low), a),
            _mm_slli_si128::<8>(high),
        );
        let d = _mm_clmulepi64_si128::<0x00>(next, constant);
        _mm_xor_si128(
            _mm_xor_si128(low, high),
            _mm_xor_si128(_mm_shuffle_epi32::<0x4e>(a), d),
        )
    }
}

#[inline]
#[target_feature(enable = "pclmulqdq,sse2")]
fn dot(a: __m128i, b: __m128i) -> __m128i {
    let mut product = Product::zero();
    product.add(a, b);
    product.reduce()
}

/// `state = dot(state ^ x0, p[8-N]) ^ ... ^ dot(x[N-1], p[7])`, reduced once.
#[inline]
#[target_feature(enable = "pclmulqdq,ssse3,sse2")]
fn absorb_n<const N: usize, const REVERSED: bool>(
    powers: &[__m128i; 8],
    state: &mut __m128i,
    blocks: [__m128i; N],
) {
    let reverse = reverse_mask();
    let mut product = Product::zero();
    for (j, block) in blocks.into_iter().enumerate() {
        let mut x = if REVERSED {
            _mm_shuffle_epi8(block, reverse)
        } else {
            block
        };
        if j == 0 {
            x = _mm_xor_si128(x, *state);
        }
        product.add(x, powers[8 - N + j]);
    }
    *state = product.reduce();
}

/// The stored powers: only `h^1 .. h^4` are kept, since a short message never
/// needs more and a key used once should not pay for them. A hash over more
/// than four blocks aggregates wider, so the other four are derived here.
#[inline]
#[target_feature(enable = "pclmulqdq,sse2")]
fn load_powers(bytes: &[u8; 128], blocks: usize) -> [__m128i; 8] {
    let stored = bytes.as_chunks::<16>().0;
    let mut powers: [__m128i; 8] = core::array::from_fn(|i| load(&stored[i]));
    if blocks > 4 {
        widen(&mut powers);
    }
    powers
}

/// Derives `h^5 .. h^8` from the stored `h^1 .. h^4`.
#[inline]
#[target_feature(enable = "pclmulqdq,sse2")]
fn widen(powers: &mut [__m128i; 8]) {
    let h4 = powers[4];
    powers[0] = dot(h4, h4);
    powers[1] = dot(h4, powers[5]);
    powers[2] = dot(h4, powers[6]);
    powers[3] = dot(h4, powers[7]);
}

// ---- the fused loops -----------------------------------------------------

/// `N` blocks: counter-mode key stream, exclusive-or, and (when `HASH`) the
/// aggregated GHASH of the ciphertext. `GCM` selects the big-endian counter at
/// bytes 12 to 15 and the byte-reversed hash view; otherwise the counter is the
/// little-endian word at bytes 0 to 3 and nothing is hashed.
#[inline]
#[target_feature(enable = "aes,pclmulqdq,ssse3,sse4.1")]
fn step<const N: usize, const ENC: bool, const HASH: bool, const GCM: bool>(
    rk: &Round,
    powers: &[__m128i; 8],
    counter: &mut __m128i,
    state: &mut __m128i,
    chunk: &mut [Block; N],
) {
    let reverse = reverse_mask();
    let one = _mm_set_epi32(0, 0, 0, 1);
    let mut stream = [_mm_setzero_si128(); N];
    for slot in &mut stream {
        *slot = if GCM {
            _mm_shuffle_epi8(*counter, reverse)
        } else {
            *counter
        };
        *counter = _mm_add_epi32(*counter, one);
    }
    let stream = aes_n(rk, stream);
    let mut hashed = [_mm_setzero_si128(); N];
    for (j, block) in chunk.iter_mut().enumerate() {
        let data = load(block);
        let out = _mm_xor_si128(data, stream[j]);
        hashed[j] = if ENC { out } else { data };
        store(block, out);
    }
    if HASH {
        absorb_n::<N, GCM>(powers, state, hashed);
    }
}

#[inline]
#[target_feature(enable = "aes,pclmulqdq,ssse3,sse4.1")]
fn run<const ENC: bool, const HASH: bool, const GCM: bool>(
    rk: &Round,
    powers: &[__m128i; 8],
    counter: &mut __m128i,
    state: &mut __m128i,
    blocks: &mut [Block],
) {
    let (chunks, rest) = blocks.as_chunks_mut::<8>();
    for chunk in chunks {
        step::<8, ENC, HASH, GCM>(rk, powers, counter, state, chunk);
    }
    macro_rules! tail {
        ($n:literal) => {
            if let Some(chunk) = rest.first_chunk_mut::<$n>() {
                step::<$n, ENC, HASH, GCM>(rk, powers, counter, state, chunk);
            }
        };
    }
    match rest.len() {
        1 => tail!(1),
        2 => tail!(2),
        3 => tail!(3),
        4 => tail!(4),
        5 => tail!(5),
        6 => tail!(6),
        7 => tail!(7),
        _ => {}
    }
}

#[inline]
#[target_feature(enable = "pclmulqdq,ssse3,sse2")]
fn absorb_run<const REVERSED: bool>(powers: &[__m128i; 8], state: &mut __m128i, blocks: &[Block]) {
    let (chunks, rest) = blocks.as_chunks::<8>();
    for chunk in chunks {
        absorb_n::<8, REVERSED>(powers, state, core::array::from_fn(|j| load(&chunk[j])));
    }
    macro_rules! tail {
        ($n:literal) => {
            if let Some(chunk) = rest.first_chunk::<$n>() {
                absorb_n::<$n, REVERSED>(powers, state, core::array::from_fn(|j| load(&chunk[j])));
            }
        };
    }
    match rest.len() {
        1 => tail!(1),
        2 => tail!(2),
        3 => tail!(3),
        4 => tail!(4),
        5 => tail!(5),
        6 => tail!(6),
        7 => tail!(7),
        _ => {}
    }
}

/// The starting counter vector: for GCM the byte-reversed block, so that the
/// big-endian counter becomes the little-endian low word an integer add steps.
#[inline]
#[target_feature(enable = "ssse3")]
fn counter_vector<const GCM: bool>(start: &Block) -> __m128i {
    let block = load(start);
    if GCM {
        _mm_shuffle_epi8(block, reverse_mask())
    } else {
        block
    }
}

#[target_feature(enable = "aes,pclmulqdq,ssse3,sse4.1")]
fn ctr_impl<const GCM: bool>(rk: &[u8; ROUND_KEY_BYTES], start: &Block, data: &mut [u8]) {
    let rk = load_keys(rk);
    let mut counter = counter_vector::<GCM>(start);
    let mut state = _mm_setzero_si128();
    let powers = [state; 8];
    let (blocks, tail) = data.as_chunks_mut::<16>();
    run::<false, false, GCM>(&rk, &powers, &mut counter, &mut state, blocks);
    if !tail.is_empty() {
        let mut last = crate::soft::partial_block(tail);
        run::<false, false, GCM>(
            &rk,
            &powers,
            &mut counter,
            &mut state,
            core::slice::from_mut(&mut last),
        );
        crate::soft::put_partial(tail, &last);
    }
}

#[target_feature(enable = "aes,pclmulqdq,ssse3,sse4.1")]
fn gcm_impl<const ENC: bool>(
    rk: &[u8; ROUND_KEY_BYTES],
    powers: &[u8; 128],
    start: &Block,
    state: &mut Block,
    blocks: &mut [Block],
) {
    let rk = load_keys(rk);
    let powers = load_powers(powers, blocks.len());
    let mut counter = counter_vector::<true>(start);
    let mut hash = load(state);
    run::<ENC, true, true>(&rk, &powers, &mut counter, &mut hash, blocks);
    store(state, hash);
}

/// One whole GCM message in a single kernel, so the round keys and powers load
/// once and the mask `E(J0)` runs beside the data instead of after it: the
/// associated data, the blocks, the padded tail and the length block, then the
/// tag. `$run` is the block loop (128-bit or wide) the kernel enables.
macro_rules! message_kernel {
    ($name:ident, $name_run:ident, $name_absorb:ident, $siv:ident, $ctr:ident, $features:literal, $run:ident) => {
        #[target_feature(enable = $features)]
        fn $ctr<const GCM: bool>(rk: &Round, start: __m128i, data: &mut [u8]) {
            let mut counter = start;
            let mut state = _mm_setzero_si128();
            let powers = [state; 8];
            let (blocks, tail) = data.as_chunks_mut::<16>();
            $run::<false, false, GCM>(rk, &powers, &mut counter, &mut state, blocks);
            if !tail.is_empty() {
                let mut last = crate::soft::partial_block(tail);
                run::<false, false, GCM>(
                    rk,
                    &powers,
                    &mut counter,
                    &mut state,
                    core::slice::from_mut(&mut last),
                );
                crate::soft::put_partial(tail, &last);
            }
        }

        /// One whole GCM-SIV message: the per-nonce keys (RFC 8452 section 4),
        /// derived from the master round keys without leaving registers, then the
        /// hash, the tag and the counter-mode pass. Returns the tag, which is
        /// `tag_in` when decrypting and is computed when sealing.
        #[target_feature(enable = $features)]
        fn $siv<const ENC: bool>(
            master: &[u8; ROUND_KEY_BYTES],
            nonce: &[u8; NONCE_LEN],
            aad: &[u8],
            buffer: &mut [u8],
            tag_in: &Block,
        ) -> Block {
            let master = load_keys(master);
            let [a, b, c] = nonce_words(nonce);
            let blocks: [__m128i; 6] = core::array::from_fn(|i| _mm_set_epi32(c, b, a, i as i32));
            let out = aes_n::<6>(&master, blocks);
            let mut powers = low_powers(_mm_unpacklo_epi64(out[0], out[1]));
            let rk = round_keys(
                _mm_unpacklo_epi64(out[2], out[3]),
                _mm_unpacklo_epi64(out[4], out[5]),
            );
            let total = aad.len().div_ceil(16) + buffer.len().div_ceil(16) + 1;
            if total > 4 {
                widen(&mut powers);
            }
            let mut hash = _mm_setzero_si128();
            let top = _mm_set_epi8(-128, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0);
            if !ENC {
                $ctr::<false>(&rk, _mm_or_si128(load(tag_in), top), buffer);
            }
            let lengths = lengths_vector::<false>(aad.len(), buffer.len());
            if total <= 8 {
                // The whole hash input is one group: one reduction, not four.
                let mut group = [_mm_setzero_si128(); 8];
                let mut count = 0;
                push_padded(&mut group, &mut count, aad);
                push_padded(&mut group, &mut count, buffer);
                group[count] = lengths;
                absorb_group::<false>(&powers, &mut hash, &group, count + 1);
            } else {
                absorb_padded::<false>(&powers, &mut hash, aad);
                absorb_padded::<false>(&powers, &mut hash, buffer);
                absorb_n::<1, false>(&powers, &mut hash, [lengths]);
            }
            let [a, b, c] = nonce_words(nonce);
            let masked = _mm_xor_si128(hash, _mm_set_epi32(0, c, b, a));
            let keep = _mm_set_epi8(
                0x7f, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
            );
            let sealed = aes_n::<1>(&rk, [_mm_and_si128(masked, keep)])[0];
            if ENC {
                $ctr::<false>(&rk, _mm_or_si128(sealed, top), buffer);
            }
            let mut tag = [0u8; 16];
            store(&mut tag, sealed);
            tag
        }

        /// The block loop of [`$name`] behind a call that loads the keys and
        /// powers itself, so the kernel keeps no key array whose address would
        /// force every register to the stack before a short message.
        #[inline(never)]
        #[target_feature(enable = $features)]
        fn $name_run<const ENC: bool>(
            rk: &[u8; ROUND_KEY_BYTES],
            powers: &[u8; 128],
            wide: bool,
            counter: &mut __m128i,
            hash: &mut __m128i,
            blocks: &mut [Block],
        ) {
            let rk = load_keys(rk);
            let powers = load_powers(powers, if wide { 5 } else { 0 });
            $run::<ENC, true, true>(&rk, &powers, counter, hash, blocks);
        }

        /// Whole blocks of associated data, as for [`$name_run`].
        #[inline(never)]
        #[target_feature(enable = $features)]
        fn $name_absorb(powers: &[u8; 128], wide: bool, hash: &mut __m128i, blocks: &[Block]) {
            let powers = load_powers(powers, if wide { 5 } else { 0 });
            absorb_run::<true>(&powers, hash, blocks);
        }

        #[target_feature(enable = $features)]
        fn $name<const ENC: bool>(
            rk: &[u8; ROUND_KEY_BYTES],
            powers: &[u8; 128],
            nonce: &[u8; NONCE_LEN],
            aad: &[u8],
            buffer: &mut [u8],
        ) -> Block {
            // Each hashed run (the associated data, the ciphertext) aggregates
            // as many blocks as it has, so the longer one sets the powers needed.
            let wide = aad.len().max(buffer.len()) / 16 > 4;
            let [a, b, c] = nonce_words(nonce);
            let with_counter = |n: u32| _mm_set_epi32(n.to_be() as i32, c, b, a);
            // Keys and powers are loaded where they are used, not held across the
            // calls below, so a short message spills nothing.
            let mut counter = _mm_shuffle_epi8(with_counter(2), reverse_mask());
            let mut hash = _mm_setzero_si128();
            let lengths = lengths_vector::<true>(aad.len(), buffer.len());
            let stored = powers.as_chunks::<16>().0;
            let z = _mm_setzero_si128();
            let (aad_blocks, aad_rest) = aad.as_chunks::<16>();
            let (blocks, tail) = buffer.as_chunks_mut::<16>();
            if !aad_blocks.is_empty() {
                $name_absorb(powers, wide, &mut hash, aad_blocks);
            }
            // Without a whole text block, the associated data's last block, the
            // text's last block and the length block share one reduction.
            let held = blocks.is_empty();
            let mut pending = [z; 3];
            let mut count = 0;
            if !aad_rest.is_empty() {
                let last = load(&crate::soft::partial_block(aad_rest));
                if held {
                    pending[count] = last;
                    count += 1;
                } else {
                    let h1 = load(&stored[7]);
                    absorb_n::<1, true>(&[z, z, z, z, z, z, z, h1], &mut hash, [last]);
                }
            }
            if !held {
                $name_run::<ENC>(rk, powers, wide, &mut counter, &mut hash, blocks);
            }
            if !tail.is_empty() {
                let opened = load(&crate::soft::partial_block(tail));
                let key_stream = aes_one(rk, _mm_shuffle_epi8(counter, reverse_mask()));
                let mut last = [0u8; 16];
                store(&mut last, _mm_xor_si128(opened, key_stream));
                crate::soft::put_partial(tail, &last);
                pending[count] = if ENC {
                    load(&crate::soft::partial_block(tail))
                } else {
                    opened
                };
                count += 1;
            }
            pending[count] = lengths;
            count += 1;
            let h = |slot: usize| load(&stored[slot]);
            match count {
                1 => absorb_n::<1, true>(&[z, z, z, z, z, z, z, h(7)], &mut hash, [pending[0]]),
                2 => absorb_n::<2, true>(
                    &[z, z, z, z, z, z, h(6), h(7)],
                    &mut hash,
                    [pending[0], pending[1]],
                ),
                _ => absorb_n::<3, true>(&[z, z, z, z, z, h(5), h(6), h(7)], &mut hash, pending),
            }
            seal_tag(rk, hash, with_counter(1))
        }
    };
}

/// The GCM tag: the byte-reversed hash masked with `E(J0)`.
#[inline]
#[target_feature(enable = "aes,ssse3,sse2")]
fn seal_tag(rk: &[u8; ROUND_KEY_BYTES], hash: __m128i, j0: __m128i) -> Block {
    let mask = aes_one(rk, j0);
    let mut tag = [0u8; 16];
    store(
        &mut tag,
        _mm_xor_si128(_mm_shuffle_epi8(hash, reverse_mask()), mask),
    );
    tag
}

/// The length block: the bit lengths of the associated data and the text as two
/// eight-byte words, big-endian for GCM and little-endian for GCM-SIV, built in
/// a register so no byte stores precede the vector load.
#[inline]
#[target_feature(enable = "sse2")]
fn lengths_vector<const BIG_ENDIAN: bool>(aad: usize, text: usize) -> __m128i {
    let (aad, text) = ((aad as u64) * 8, (text as u64) * 8);
    if BIG_ENDIAN {
        _mm_set_epi64x(text.swap_bytes() as i64, aad.swap_bytes() as i64)
    } else {
        _mm_set_epi64x(text as i64, aad as i64)
    }
}

/// The nonce as three little-endian words, so a block is built in registers
/// instead of through byte stores a vector load cannot forward from.
#[inline]
fn nonce_words(nonce: &[u8; NONCE_LEN]) -> [i32; 3] {
    let words = nonce.as_chunks::<4>().0;
    [0, 1, 2].map(|i| i32::from_le_bytes(words[i]))
}

/// Appends `data` to `group` as blocks, zero-padding a final partial block.
///
/// The caller has bounded the blocks of all appended data (and one more) by the
/// capacity of `group`.
#[inline]
#[target_feature(enable = "sse2")]
fn push_padded(group: &mut [__m128i; 8], count: &mut usize, data: &[u8]) {
    let (blocks, rest) = data.as_chunks::<16>();
    for block in blocks {
        group[*count] = load(block);
        *count += 1;
    }
    if !rest.is_empty() {
        group[*count] = load(&crate::soft::partial_block(rest));
        *count += 1;
    }
}

/// Hashes the first `count` blocks of `group` (at most eight) as one
/// aggregated group with a single reduction.
#[inline]
#[target_feature(enable = "pclmulqdq,ssse3,sse2")]
fn absorb_group<const REVERSED: bool>(
    powers: &[__m128i; 8],
    hash: &mut __m128i,
    group: &[__m128i; 8],
    count: usize,
) {
    macro_rules! of {
        ($n:literal) => {
            absorb_n::<$n, REVERSED>(powers, hash, core::array::from_fn(|j| group[j]))
        };
    }
    match count {
        1 => of!(1),
        2 => of!(2),
        3 => of!(3),
        4 => of!(4),
        5 => of!(5),
        6 => of!(6),
        7 => of!(7),
        8 => of!(8),
        _ => {}
    }
}

/// Absorbs `data` into `hash`, zero-padding a final partial block.
#[inline]
#[target_feature(enable = "pclmulqdq,ssse3,sse2")]
fn absorb_padded<const REVERSED: bool>(powers: &[__m128i; 8], hash: &mut __m128i, data: &[u8]) {
    let (blocks, rest) = data.as_chunks::<16>();
    absorb_run::<REVERSED>(powers, hash, blocks);
    if !rest.is_empty() {
        let last = crate::soft::partial_block(rest);
        absorb_n::<1, REVERSED>(powers, hash, [load(&last)]);
    }
}

message_kernel!(
    message_impl,
    message_run,
    message_absorb,
    siv_impl,
    siv_ctr,
    "aes,pclmulqdq,ssse3,sse4.1",
    run
);

#[target_feature(enable = "aes,sse2")]
fn encrypt_impl(rk: &[u8; ROUND_KEY_BYTES], blocks: &mut [Block]) {
    let rk = load_keys(rk);
    for chunk in blocks.chunks_mut(8) {
        macro_rules! group {
            ($n:literal) => {
                if let Some(group) = chunk.first_chunk_mut::<$n>() {
                    let out = aes_n::<$n>(&rk, core::array::from_fn(|j| load(&group[j])));
                    for (block, value) in group.iter_mut().zip(out) {
                        store(block, value);
                    }
                }
            };
        }
        match chunk.len() {
            1 => group!(1),
            2 => group!(2),
            3 => group!(3),
            4 => group!(4),
            5 => group!(5),
            6 => group!(6),
            7 => group!(7),
            _ => group!(8),
        }
    }
}

#[target_feature(enable = "pclmulqdq,sse2")]
fn powers_impl(h: &Block) -> [u8; 128] {
    let mut out = [0u8; 128];
    store_powers(load(h), &mut out);
    out
}

/// `h^1 .. h^4` in the four high slots, the others zero.
#[inline]
#[target_feature(enable = "pclmulqdq,sse2")]
fn low_powers(h: __m128i) -> [__m128i; 8] {
    let z = _mm_setzero_si128();
    let h2 = dot(h, h);
    let h3 = dot(h2, h);
    let h4 = dot(h2, h2);
    [z, z, z, z, h4, h3, h2, h]
}

/// Stores `h^1 .. h^4` in the four high slots.
#[inline]
#[target_feature(enable = "pclmulqdq,sse2")]
fn store_powers(h: __m128i, out: &mut [u8; 128]) {
    let slots = out.as_chunks_mut::<16>().0;
    let h2 = dot(h, h);
    let h3 = dot(h2, h);
    let h4 = dot(h2, h2);
    for (slot, power) in slots[4..].iter_mut().zip([h4, h3, h2, h]) {
        store(slot, power);
    }
}

#[target_feature(enable = "pclmulqdq,ssse3,sse2")]
fn absorb_impl<const REVERSED: bool>(powers: &[u8; 128], state: &mut Block, blocks: &[Block]) {
    let powers = load_powers(powers, blocks.len());
    let mut hash = load(state);
    absorb_run::<REVERSED>(&powers, &mut hash, blocks);
    store(state, hash);
}

impl Cpu {
    /// The FIPS 197 key expansion.
    pub(crate) fn expand(self, key: &[u8; 32]) -> SecretArray<u8, ROUND_KEY_BYTES> {
        let mut out = SecretArray::new([0u8; ROUND_KEY_BYTES]);
        // SAFETY: a `Cpu` exists only after `detect` found `aes`, SSSE3 and SSE2.
        unsafe { expand_key(key, &mut out) };
        out
    }

    pub(crate) fn encrypt_blocks(self, rk: &[u8; ROUND_KEY_BYTES], blocks: &mut [Block]) {
        // SAFETY: a `Cpu` exists only after `detect` found `aes` and SSE2.
        unsafe { encrypt_impl(rk, blocks) }
    }

    pub(crate) fn ctr(
        self,
        layout: Counter,
        rk: &[u8; ROUND_KEY_BYTES],
        start: &Block,
        data: &mut [u8],
    ) {
        // SAFETY: a `Cpu` exists only after `detect` found every feature the
        // kernels enable.
        unsafe {
            match layout {
                Counter::Gcm => ctr_impl::<true>(rk, start, data),
                Counter::Siv => ctr_impl::<false>(rk, start, data),
            }
        }
    }

    /// Counter mode fused with GHASH over the ciphertext of whole blocks.
    pub(crate) fn gcm(
        self,
        encrypt: bool,
        rk: &[u8; ROUND_KEY_BYTES],
        powers: &[u8; 128],
        start: &Block,
        state: &mut Block,
        blocks: &mut [Block],
    ) {
        // SAFETY: as for `ctr`.
        unsafe {
            if encrypt {
                gcm_impl::<true>(rk, powers, start, state, blocks);
            } else {
                gcm_impl::<false>(rk, powers, start, state, blocks);
            }
        }
    }

    /// A whole GCM-SIV message under the key-generating key whose round keys
    /// are `master`. `tag` is the tag to open when decrypting and is overwritten
    /// with the tag the message computes; `frame` is the nonce and the associated
    /// data.
    pub(crate) fn siv_message(
        self,
        encrypt: bool,
        master: &[u8; ROUND_KEY_BYTES],
        (nonce, aad): (&[u8; NONCE_LEN], &[u8]),
        buffer: &mut [u8],
        tag: &mut Block,
    ) {
        // SAFETY: as for `ctr`.
        *tag = unsafe {
            if encrypt {
                siv_impl::<true>(master, nonce, aad, buffer, tag)
            } else {
                siv_impl::<false>(master, nonce, aad, buffer, tag)
            }
        };
    }

    /// A whole GCM message in one kernel; returns the tag.
    pub(crate) fn gcm_message(
        self,
        encrypt: bool,
        rk: &[u8; ROUND_KEY_BYTES],
        powers: &[u8; 128],
        nonce: &[u8; NONCE_LEN],
        aad: &[u8],
        buffer: &mut [u8],
    ) -> Block {
        // SAFETY: as for `ctr`.
        unsafe {
            if encrypt {
                message_impl::<true>(rk, powers, nonce, aad, buffer)
            } else {
                message_impl::<false>(rk, powers, nonce, aad, buffer)
            }
        }
    }

    /// The eight descending powers `h^8 .. h^1` in the `dot` sense.
    pub(crate) fn powers(self, h: &Block) -> [u8; 128] {
        // SAFETY: as for `ctr`.
        unsafe { powers_impl(h) }
    }

    pub(crate) fn absorb(
        self,
        reversed: bool,
        powers: &[u8; 128],
        state: &mut Block,
        blocks: &[Block],
    ) {
        // SAFETY: as for `ctr`.
        unsafe {
            if reversed {
                absorb_impl::<true>(powers, state, blocks);
            } else {
                absorb_impl::<false>(powers, state, blocks);
            }
        }
    }
}

/// Proof that the processor also runs VAES, `vpclmulqdq` and AVX2.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Vaes(pub(crate) Cpu);

impl Vaes {
    pub(crate) fn detect() -> Option<Self> {
        let cpu = Cpu::detect()?;
        (std::is_x86_feature_detected!("vaes")
            && std::is_x86_feature_detected!("vpclmulqdq")
            && std::is_x86_feature_detected!("avx2"))
        .then_some(Self(cpu))
    }
}

// ---- the wide kernels: two blocks per 256-bit register --------------------

#[inline]
fn load32(bytes: &[u8; 32]) -> __m256i {
    // SAFETY: `bytes` refers to thirty-two readable bytes and the load has no
    // alignment requirement; the caller's `avx` target feature is enabled by
    // every function that reaches here.
    unsafe { _mm256_loadu_si256(bytes.as_ptr().cast()) }
}

#[inline]
fn store32(bytes: &mut [u8; 32], value: __m256i) {
    // SAFETY: `bytes` refers to thirty-two writable bytes and the store has no
    // alignment requirement; see `load32` for the feature.
    unsafe { _mm256_storeu_si256(bytes.as_mut_ptr().cast(), value) }
}

/// The wide counterpart of [`Product`]: each lane sums its own products, and
/// the lanes are folded before the one 128-bit reduction.
#[derive(Clone, Copy)]
struct WideProduct {
    low: __m256i,
    high: __m256i,
    middle: __m256i,
}

impl WideProduct {
    #[inline]
    #[target_feature(enable = "avx2")]
    fn zero() -> Self {
        let z = _mm256_setzero_si256();
        Self {
            low: z,
            high: z,
            middle: z,
        }
    }

    #[inline]
    #[target_feature(enable = "avx2,vpclmulqdq")]
    fn add(&mut self, x: __m256i, h: __m256i) {
        self.low = _mm256_xor_si256(self.low, _mm256_clmulepi64_epi128::<0x00>(x, h));
        self.high = _mm256_xor_si256(self.high, _mm256_clmulepi64_epi128::<0x11>(x, h));
        let cross = _mm256_xor_si256(
            _mm256_clmulepi64_epi128::<0x01>(x, h),
            _mm256_clmulepi64_epi128::<0x10>(x, h),
        );
        self.middle = _mm256_xor_si256(self.middle, cross);
    }

    #[inline]
    #[target_feature(enable = "avx2,pclmulqdq")]
    fn reduce(self) -> __m128i {
        let fold =
            |v: __m256i| _mm_xor_si128(_mm256_castsi256_si128(v), _mm256_extracti128_si256::<1>(v));
        Product {
            low: fold(self.low),
            high: fold(self.high),
            middle: fold(self.middle),
        }
        .reduce()
    }
}

#[inline]
#[target_feature(enable = "avx2")]
fn reverse_mask_wide() -> __m256i {
    let lane = reverse_mask();
    _mm256_set_m128i(lane, lane)
}

/// Sixteen blocks as eight registers, hashed as two aggregated groups of eight.
#[inline]
#[target_feature(enable = "avx2,vaes,vpclmulqdq,pclmulqdq,aes,ssse3,sse4.1")]
fn absorb_sixteen<const REVERSED: bool>(
    powers: &[__m256i; 4],
    state: &mut __m128i,
    data: [__m256i; 8],
) {
    let reverse = reverse_mask_wide();
    for group in data.as_chunks::<4>().0 {
        let mut product = WideProduct::zero();
        for (i, block) in group.iter().enumerate() {
            let mut x = if REVERSED {
                _mm256_shuffle_epi8(*block, reverse)
            } else {
                *block
            };
            if i == 0 {
                x = _mm256_xor_si256(x, _mm256_zextsi128_si256(*state));
            }
            product.add(x, powers[i]);
        }
        *state = product.reduce();
    }
}

#[inline]
#[target_feature(enable = "avx")]
fn load_powers_wide(powers: &[__m128i; 8]) -> [__m256i; 4] {
    core::array::from_fn(|i| _mm256_set_m128i(powers[2 * i + 1], powers[2 * i]))
}

/// Sixteen blocks: key stream, exclusive-or and (when `HASH`) the hash of the
/// ciphertext, on eight 256-bit registers in flight.
#[inline]
#[target_feature(enable = "avx2,vaes,vpclmulqdq,pclmulqdq,aes,ssse3,sse4.1")]
fn step_wide<const ENC: bool, const HASH: bool, const GCM: bool>(
    rk: &[__m256i; 15],
    powers: &[__m256i; 4],
    counter: &mut __m256i,
    state: &mut __m128i,
    chunk: &mut [Block; 16],
) {
    let reverse = reverse_mask_wide();
    let two = _mm256_set_m128i(_mm_set_epi32(0, 0, 0, 2), _mm_set_epi32(0, 0, 0, 2));
    let mut stream = [_mm256_setzero_si256(); 8];
    for slot in &mut stream {
        *slot = if GCM {
            _mm256_shuffle_epi8(*counter, reverse)
        } else {
            *counter
        };
        *counter = _mm256_add_epi32(*counter, two);
    }
    for block in &mut stream {
        *block = _mm256_xor_si256(*block, rk[0]);
    }
    for key in &rk[1..14] {
        for block in &mut stream {
            *block = _mm256_aesenc_epi128(*block, *key);
        }
    }
    for block in &mut stream {
        *block = _mm256_aesenclast_epi128(*block, rk[14]);
    }
    let pairs = chunk.as_flattened_mut().as_chunks_mut::<32>().0;
    let mut hashed = [_mm256_setzero_si256(); 8];
    for (i, pair) in pairs.iter_mut().enumerate() {
        let data = load32(pair);
        let out = _mm256_xor_si256(data, stream[i]);
        hashed[i] = if ENC { out } else { data };
        store32(pair, out);
    }
    if HASH {
        absorb_sixteen::<GCM>(powers, state, hashed);
    }
}

/// Runs whole groups of sixteen blocks, then hands the rest to the 128-bit loop.
#[inline]
#[target_feature(enable = "avx2,vaes,vpclmulqdq,pclmulqdq,aes,ssse3,sse4.1")]
fn run_wide<const ENC: bool, const HASH: bool, const GCM: bool>(
    rk: &Round,
    powers: &[__m128i; 8],
    counter: &mut __m128i,
    state: &mut __m128i,
    blocks: &mut [Block],
) {
    let (groups, rest) = blocks.as_chunks_mut::<16>();
    if !groups.is_empty() {
        let rk_wide: [__m256i; 15] = core::array::from_fn(|i| _mm256_broadcastsi128_si256(rk[i]));
        let powers_wide = load_powers_wide(powers);
        let next = _mm_add_epi32(*counter, _mm_set_epi32(0, 0, 0, 1));
        let mut wide = _mm256_set_m128i(next, *counter);
        for group in groups {
            step_wide::<ENC, HASH, GCM>(&rk_wide, &powers_wide, &mut wide, state, group);
        }
        *counter = _mm256_castsi256_si128(wide);
    }
    run::<ENC, HASH, GCM>(rk, powers, counter, state, rest);
}

#[target_feature(enable = "avx2,vaes,vpclmulqdq,pclmulqdq,aes,ssse3,sse4.1")]
fn ctr_wide_impl<const GCM: bool>(rk: &[u8; ROUND_KEY_BYTES], start: &Block, data: &mut [u8]) {
    let rk = load_keys(rk);
    let mut counter = counter_vector::<GCM>(start);
    let mut state = _mm_setzero_si128();
    let powers = [state; 8];
    let (blocks, tail) = data.as_chunks_mut::<16>();
    run_wide::<false, false, GCM>(&rk, &powers, &mut counter, &mut state, blocks);
    if !tail.is_empty() {
        let mut last = crate::soft::partial_block(tail);
        run::<false, false, GCM>(
            &rk,
            &powers,
            &mut counter,
            &mut state,
            core::slice::from_mut(&mut last),
        );
        crate::soft::put_partial(tail, &last);
    }
}

#[target_feature(enable = "avx2,vaes,vpclmulqdq,pclmulqdq,aes,ssse3,sse4.1")]
fn gcm_wide_impl<const ENC: bool>(
    rk: &[u8; ROUND_KEY_BYTES],
    powers: &[u8; 128],
    start: &Block,
    state: &mut Block,
    blocks: &mut [Block],
) {
    let rk = load_keys(rk);
    let powers = load_powers(powers, blocks.len());
    let mut counter = counter_vector::<true>(start);
    let mut hash = load(state);
    run_wide::<ENC, true, true>(&rk, &powers, &mut counter, &mut hash, blocks);
    store(state, hash);
}

message_kernel!(
    message_wide_impl,
    message_wide_run,
    message_wide_absorb,
    siv_wide_impl,
    siv_wide_ctr,
    "avx2,vaes,vpclmulqdq,pclmulqdq,aes,ssse3,sse4.1",
    run_wide
);

#[target_feature(enable = "avx2,vaes,vpclmulqdq,pclmulqdq,aes,ssse3,sse4.1")]
fn absorb_wide_impl<const REVERSED: bool>(powers: &[u8; 128], state: &mut Block, blocks: &[Block]) {
    let powers = load_powers(powers, blocks.len());
    let mut hash = load(state);
    let (groups, rest) = blocks.as_chunks::<16>();
    if !groups.is_empty() {
        let powers_wide = load_powers_wide(&powers);
        for group in groups {
            let pairs = group.as_flattened().as_chunks::<32>().0;
            let data: [__m256i; 8] = core::array::from_fn(|i| load32(&pairs[i]));
            absorb_sixteen::<REVERSED>(&powers_wide, &mut hash, data);
        }
    }
    absorb_run::<REVERSED>(&powers, &mut hash, rest);
    store(state, hash);
}

impl Vaes {
    /// A whole GCM-SIV message under the key-generating key whose round keys
    /// are `master`; see [`Cpu::siv_message`].
    pub(crate) fn siv_message(
        self,
        encrypt: bool,
        master: &[u8; ROUND_KEY_BYTES],
        (nonce, aad): (&[u8; NONCE_LEN], &[u8]),
        buffer: &mut [u8],
        tag: &mut Block,
    ) {
        // SAFETY: as for `ctr`.
        *tag = unsafe {
            if encrypt {
                siv_wide_impl::<true>(master, nonce, aad, buffer, tag)
            } else {
                siv_wide_impl::<false>(master, nonce, aad, buffer, tag)
            }
        };
    }

    /// A whole GCM message in one kernel; returns the tag.
    pub(crate) fn gcm_message(
        self,
        encrypt: bool,
        rk: &[u8; ROUND_KEY_BYTES],
        powers: &[u8; 128],
        nonce: &[u8; NONCE_LEN],
        aad: &[u8],
        buffer: &mut [u8],
    ) -> Block {
        // SAFETY: as for `ctr`.
        unsafe {
            if encrypt {
                message_wide_impl::<true>(rk, powers, nonce, aad, buffer)
            } else {
                message_wide_impl::<false>(rk, powers, nonce, aad, buffer)
            }
        }
    }

    pub(crate) fn ctr(
        self,
        layout: Counter,
        rk: &[u8; ROUND_KEY_BYTES],
        start: &Block,
        data: &mut [u8],
    ) {
        // SAFETY: a `Vaes` exists only after `detect` found every feature the
        // wide kernels enable.
        unsafe {
            match layout {
                Counter::Gcm => ctr_wide_impl::<true>(rk, start, data),
                Counter::Siv => ctr_wide_impl::<false>(rk, start, data),
            }
        }
    }

    pub(crate) fn gcm(
        self,
        encrypt: bool,
        rk: &[u8; ROUND_KEY_BYTES],
        powers: &[u8; 128],
        start: &Block,
        state: &mut Block,
        blocks: &mut [Block],
    ) {
        // SAFETY: as for `ctr`.
        unsafe {
            if encrypt {
                gcm_wide_impl::<true>(rk, powers, start, state, blocks);
            } else {
                gcm_wide_impl::<false>(rk, powers, start, state, blocks);
            }
        }
    }

    pub(crate) fn absorb(
        self,
        reversed: bool,
        powers: &[u8; 128],
        state: &mut Block,
        blocks: &[Block],
    ) {
        // SAFETY: as for `ctr`.
        unsafe {
            if reversed {
                absorb_wide_impl::<true>(powers, state, blocks);
            } else {
                absorb_wide_impl::<false>(powers, state, blocks);
            }
        }
    }
}
