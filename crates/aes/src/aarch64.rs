// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The little-endian Armv8 kernels: the `AESE`/`AESMC` instructions for the
//! block cipher and `PMULL` for the universal hash.
//!
//! # Safety argument
//!
//! Every kernel is a `#[target_feature]` function reachable only through a
//! method of [`Cpu`], a token with a private field built only by
//! [`Cpu::detect`], which asks the processor for `aes` and `pmull`. Holding a
//! token is the proof that the instructions exist. The only other `unsafe`
//! operation is an unaligned vector load or store through a reference to
//! exactly sixteen bytes.
//!
//! # Shape
//!
//! The same shape as the x86-64 kernel: eight counter blocks in flight, then
//! one aggregated multiplication by the eight powers of the hash key and one
//! Montgomery reduction per eight blocks.

use core::arch::aarch64::{
    uint8x16_t, vaeseq_u8, vaesmcq_u8, vdupq_n_u8, vdupq_n_u32, veorq_u8, vextq_u8, vgetq_lane_u32,
    vgetq_lane_u64, vld1q_u8, vmull_p64, vreinterpretq_u8_p128, vreinterpretq_u8_u32,
    vreinterpretq_u32_u8, vreinterpretq_u64_u8, vrev64q_u8, vsetq_lane_u32, vst1q_u8,
};

use purrdf_hash::SecretArray;

use crate::soft::{self, Counter};
use crate::{Block, ROUND_KEY_BYTES};

/// Proof that the processor runs the Armv8 AES and PMULL instructions.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Cpu(());

impl Cpu {
    pub(crate) fn detect() -> Option<Self> {
        (std::arch::is_aarch64_feature_detected!("aes")
            && std::arch::is_aarch64_feature_detected!("pmull"))
        .then_some(Self(()))
    }
}

type Round = [uint8x16_t; 15];

#[inline]
fn load(block: &Block) -> uint8x16_t {
    // SAFETY: `block` refers to sixteen readable bytes; `vld1q_u8` has no
    // alignment requirement and NEON is part of the 64-bit Arm baseline.
    unsafe { vld1q_u8(block.as_ptr()) }
}

#[inline]
fn store(block: &mut Block, value: uint8x16_t) {
    // SAFETY: `block` refers to sixteen writable bytes; `vst1q_u8` has no
    // alignment requirement and NEON is part of the 64-bit Arm baseline.
    unsafe { vst1q_u8(block.as_mut_ptr(), value) }
}

#[inline]
fn load_keys(bytes: &[u8; ROUND_KEY_BYTES]) -> Round {
    let blocks = bytes.as_chunks::<16>().0;
    core::array::from_fn(|i| load(&blocks[i]))
}

#[inline]
#[target_feature(enable = "neon")]
fn zero() -> uint8x16_t {
    vdupq_n_u8(0)
}

#[inline]
#[target_feature(enable = "neon")]
fn xor(a: uint8x16_t, b: uint8x16_t) -> uint8x16_t {
    veorq_u8(a, b)
}

/// All sixteen bytes reversed.
#[inline]
#[target_feature(enable = "neon")]
fn reverse(x: uint8x16_t) -> uint8x16_t {
    let r = vrev64q_u8(x);
    vextq_u8::<8>(r, r)
}

#[inline]
#[target_feature(enable = "neon")]
fn swap_halves(x: uint8x16_t) -> uint8x16_t {
    vextq_u8::<8>(x, x)
}

/// `[0, x.low]`: the low half moved up, as `_mm_slli_si128(x, 8)`.
#[inline]
#[target_feature(enable = "neon")]
fn low_to_high(x: uint8x16_t) -> uint8x16_t {
    vextq_u8::<8>(zero(), x)
}

/// `[x.high, 0]`: the high half moved down, as `_mm_srli_si128(x, 8)`.
#[inline]
#[target_feature(enable = "neon")]
fn high_to_low(x: uint8x16_t) -> uint8x16_t {
    vextq_u8::<8>(x, zero())
}

#[inline]
#[target_feature(enable = "neon")]
fn lane(x: uint8x16_t, high: bool) -> u64 {
    let words = vreinterpretq_u64_u8(x);
    if high {
        vgetq_lane_u64::<1>(words)
    } else {
        vgetq_lane_u64::<0>(words)
    }
}

/// The carry-less product of one 64-bit half of each operand.
#[inline]
#[target_feature(enable = "neon,aes")]
fn clmul(a: uint8x16_t, a_high: bool, b: uint8x16_t, b_high: bool) -> uint8x16_t {
    vreinterpretq_u8_p128(vmull_p64(lane(a, a_high), lane(b, b_high)))
}

// ---- key expansion -------------------------------------------------------

/// `SubWord` through `AESE` with a zero round key: with four equal columns,
/// `ShiftRows` is the identity, so the instruction is `SubBytes` alone.
#[inline]
#[target_feature(enable = "neon,aes")]
fn sub_word(word: u32) -> u32 {
    let spread = vreinterpretq_u8_u32(vdupq_n_u32(word));
    vgetq_lane_u32::<0>(vreinterpretq_u32_u8(vaeseq_u8(spread, zero())))
}

#[target_feature(enable = "neon,aes")]
fn expand_key(key: &[u8; 32]) -> SecretArray<u8, ROUND_KEY_BYTES> {
    soft::expand_with(key, |word| sub_word(word))
}

// ---- the block cipher ----------------------------------------------------

#[inline]
#[target_feature(enable = "neon,aes")]
fn aes_n<const N: usize>(rk: &Round, mut blocks: [uint8x16_t; N]) -> [uint8x16_t; N] {
    for key in &rk[..13] {
        for block in &mut blocks {
            *block = vaesmcq_u8(vaeseq_u8(*block, *key));
        }
    }
    for block in &mut blocks {
        *block = xor(vaeseq_u8(*block, rk[13]), rk[14]);
    }
    blocks
}

// ---- the universal hash --------------------------------------------------

#[derive(Clone, Copy)]
struct Product {
    low: uint8x16_t,
    high: uint8x16_t,
    middle: uint8x16_t,
}

impl Product {
    #[inline]
    #[target_feature(enable = "neon")]
    fn zero() -> Self {
        Self {
            low: zero(),
            high: zero(),
            middle: zero(),
        }
    }

    #[inline]
    #[target_feature(enable = "neon,aes")]
    fn add(&mut self, x: uint8x16_t, h: uint8x16_t) {
        self.low = xor(self.low, clmul(x, false, h, false));
        self.high = xor(self.high, clmul(x, true, h, true));
        let cross = xor(clmul(x, true, h, false), clmul(x, false, h, true));
        self.middle = xor(self.middle, cross);
    }

    /// The Montgomery reduction by `x^128`; see the x86-64 kernel.
    #[inline]
    #[target_feature(enable = "neon,aes")]
    fn reduce(self) -> uint8x16_t {
        const CONSTANT: u64 = 0xC200_0000_0000_0000;
        let low = xor(self.low, low_to_high(self.middle));
        let high = xor(self.high, high_to_low(self.middle));
        let a = vreinterpretq_u8_p128(vmull_p64(lane(low, false), CONSTANT));
        let next = xor(xor(swap_halves(low), a), low_to_high(high));
        let d = vreinterpretq_u8_p128(vmull_p64(lane(next, false), CONSTANT));
        xor(xor(low, high), xor(swap_halves(a), d))
    }
}

#[inline]
#[target_feature(enable = "neon,aes")]
fn dot(a: uint8x16_t, b: uint8x16_t) -> uint8x16_t {
    let mut product = Product::zero();
    product.add(a, b);
    product.reduce()
}

#[inline]
#[target_feature(enable = "neon,aes")]
fn absorb_n<const N: usize, const REVERSED: bool>(
    powers: &[uint8x16_t; 8],
    state: &mut uint8x16_t,
    blocks: [uint8x16_t; N],
) {
    let mut product = Product::zero();
    for (j, block) in blocks.into_iter().enumerate() {
        let mut x = if REVERSED { reverse(block) } else { block };
        if j == 0 {
            x = xor(x, *state);
        }
        product.add(x, powers[8 - N + j]);
    }
    *state = product.reduce();
}

fn load_powers(bytes: &[u8; 128]) -> [uint8x16_t; 8] {
    let blocks = bytes.as_chunks::<16>().0;
    core::array::from_fn(|i| load(&blocks[i]))
}

// ---- the fused loops -----------------------------------------------------

/// A counter block with its 32-bit counter set: big-endian at bytes 12 to 15
/// for GCM, little-endian at bytes 0 to 3 otherwise.
#[inline]
#[target_feature(enable = "neon")]
fn with_counter<const GCM: bool>(template: uint8x16_t, counter: u32) -> uint8x16_t {
    let words = vreinterpretq_u32_u8(template);
    let set = if GCM {
        vsetq_lane_u32::<3>(counter.swap_bytes(), words)
    } else {
        vsetq_lane_u32::<0>(counter, words)
    };
    vreinterpretq_u8_u32(set)
}

#[inline]
#[target_feature(enable = "neon,aes")]
fn step<const N: usize, const ENC: bool, const HASH: bool, const GCM: bool>(
    rk: &Round,
    powers: &[uint8x16_t; 8],
    template: uint8x16_t,
    counter: &mut u32,
    state: &mut uint8x16_t,
    chunk: &mut [Block; N],
) {
    let mut stream = [zero(); N];
    for slot in &mut stream {
        *slot = with_counter::<GCM>(template, *counter);
        *counter = counter.wrapping_add(1);
    }
    let stream = aes_n(rk, stream);
    let mut hashed = [zero(); N];
    for (j, block) in chunk.iter_mut().enumerate() {
        let data = load(block);
        let out = xor(data, stream[j]);
        hashed[j] = if ENC { out } else { data };
        store(block, out);
    }
    if HASH {
        absorb_n::<N, GCM>(powers, state, hashed);
    }
}

#[target_feature(enable = "neon,aes")]
fn run<const ENC: bool, const HASH: bool, const GCM: bool>(
    rk: &Round,
    powers: &[uint8x16_t; 8],
    template: uint8x16_t,
    counter: &mut u32,
    state: &mut uint8x16_t,
    blocks: &mut [Block],
) {
    let (chunks, rest) = blocks.as_chunks_mut::<8>();
    for chunk in chunks {
        step::<8, ENC, HASH, GCM>(rk, powers, template, counter, state, chunk);
    }
    macro_rules! tail {
        ($n:literal) => {
            if let Some(chunk) = rest.first_chunk_mut::<$n>() {
                step::<$n, ENC, HASH, GCM>(rk, powers, template, counter, state, chunk);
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

#[target_feature(enable = "neon,aes")]
fn absorb_run<const REVERSED: bool>(
    powers: &[uint8x16_t; 8],
    state: &mut uint8x16_t,
    blocks: &[Block],
) {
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

#[inline(never)]
#[target_feature(enable = "neon,aes")]
fn ctr_impl<const GCM: bool>(rk: &[u8; ROUND_KEY_BYTES], start: &Block, data: &mut [u8]) {
    let rk = load_keys(rk);
    let layout = if GCM { Counter::Gcm } else { Counter::Siv };
    let mut counter = layout.read(start);
    let template = load(start);
    let mut state = zero();
    let powers = [state; 8];
    let (blocks, tail) = data.as_chunks_mut::<16>();
    run::<false, false, GCM>(&rk, &powers, template, &mut counter, &mut state, blocks);
    if !tail.is_empty() {
        let mut last = soft::partial_block(tail);
        run::<false, false, GCM>(
            &rk,
            &powers,
            template,
            &mut counter,
            &mut state,
            core::slice::from_mut(&mut last),
        );
        soft::put_partial(tail, &last);
    }
}

#[inline(never)]
#[target_feature(enable = "neon,aes")]
fn gcm_impl<const ENC: bool>(
    rk: &[u8; ROUND_KEY_BYTES],
    powers: &[u8; 128],
    start: &Block,
    state: &mut Block,
    blocks: &mut [Block],
) {
    let rk = load_keys(rk);
    let powers = load_powers(powers);
    let mut counter = Counter::Gcm.read(start);
    let mut hash = load(state);
    run::<ENC, true, true>(&rk, &powers, load(start), &mut counter, &mut hash, blocks);
    store(state, hash);
}

#[target_feature(enable = "neon,aes")]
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

#[target_feature(enable = "neon,aes")]
fn powers_impl(h: &Block) -> [u8; 128] {
    let h = load(h);
    let mut out = [0u8; 128];
    let slots = out.as_chunks_mut::<16>().0;
    store(&mut slots[7], h);
    // Depth three instead of seven: each level multiplies powers already known.
    let h2 = dot(h, h);
    let h3 = dot(h2, h);
    let h4 = dot(h2, h2);
    let powers = [
        dot(h4, h4),
        dot(h4, h3),
        dot(h4, h2),
        dot(h4, h),
        h4,
        h3,
        h2,
    ];
    for (slot, power) in slots.iter_mut().zip(powers) {
        store(slot, power);
    }
    out
}

#[target_feature(enable = "neon,aes")]
fn absorb_impl<const REVERSED: bool>(powers: &[u8; 128], state: &mut Block, blocks: &[Block]) {
    let powers = load_powers(powers);
    let mut hash = load(state);
    absorb_run::<REVERSED>(&powers, &mut hash, blocks);
    store(state, hash);
}

impl Cpu {
    /// The FIPS 197 key expansion.
    pub(crate) fn expand(self, key: &[u8; 32]) -> SecretArray<u8, ROUND_KEY_BYTES> {
        // SAFETY: a `Cpu` exists only after `detect` found `aes` and `pmull`.
        unsafe { expand_key(key) }
    }

    pub(crate) fn encrypt_blocks(self, rk: &[u8; ROUND_KEY_BYTES], blocks: &mut [Block]) {
        // SAFETY: as for `expand`.
        unsafe { encrypt_impl(rk, blocks) }
    }

    pub(crate) fn ctr(
        self,
        layout: Counter,
        rk: &[u8; ROUND_KEY_BYTES],
        start: &Block,
        data: &mut [u8],
    ) {
        // SAFETY: as for `expand`.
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
        // SAFETY: as for `expand`.
        unsafe {
            if encrypt {
                gcm_impl::<true>(rk, powers, start, state, blocks);
            } else {
                gcm_impl::<false>(rk, powers, start, state, blocks);
            }
        }
    }

    /// The eight descending powers `h^8 .. h^1` in the `dot` sense.
    pub(crate) fn powers(self, h: &Block) -> [u8; 128] {
        // SAFETY: as for `expand`.
        unsafe { powers_impl(h) }
    }

    pub(crate) fn absorb(
        self,
        reversed: bool,
        powers: &[u8; 128],
        state: &mut Block,
        blocks: &[Block],
    ) {
        // SAFETY: as for `expand`.
        unsafe {
            if reversed {
                absorb_impl::<true>(powers, state, blocks);
            } else {
                absorb_impl::<false>(powers, state, blocks);
            }
        }
    }
}
