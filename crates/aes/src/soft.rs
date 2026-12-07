// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The portable kernels: bit-sliced AES-256 and carry-less multiplication
//! built from integer multiplies.
//!
//! Nothing here branches on, or indexes memory by, a secret. The S-box is the
//! 113-gate Boyar and Peralta circuit evaluated on bit planes, so every
//! operation is a bitwise instruction on whole words; `ShiftRows` and
//! `MixColumns` are masks and shifts of those words. Four blocks share one set
//! of eight 64-bit planes, plane `k` holding bit `k` of each of the 64 state
//! bytes, byte `i` of block `b` at bit `16 b + i`. The carry-less multiply
//! interleaves its operands over four residue classes so that integer carries
//! land only in bits the mask discards. The only multiplier operand is
//! secret-derived data, and `u64` multiplication takes data-independent time
//! on every target this crate builds for.

use purrdf_hash::SecretArray;

use crate::{Block, ROUND_KEY_BYTES, ROUNDS};

/// Eight bit planes of four blocks.
type Planes = [u64; 8];

/// Bit-sliced round keys: fifteen keys of eight planes, each key replicated
/// across the four block slots.
pub(crate) type PlaneKeys = SecretArray<u16, { 8 * (ROUNDS + 1) }>;

/// Which `(column, row)` positions of each 16-bit block group a mask keeps.
#[derive(Clone, Copy)]
enum Keep {
    /// Every position of one row.
    Row(usize),
    /// Rows 0 to 2.
    RowsBelow3,
    /// Row `r` where the column stays in the group when shifted by `r`.
    Stay(usize),
    /// Row `r` where the column wraps when shifted by `r`.
    Wrap(usize),
}

/// Bit mask over four 16-bit block groups (bit `16 b + 4 c + r`).
const fn select(keep: Keep) -> u64 {
    let mut mask = 0u64;
    let mut block = 0;
    while block < 4 {
        let mut column = 0;
        while column < 4 {
            let mut row = 0;
            while row < 4 {
                let kept = match keep {
                    Keep::Row(r) => row == r,
                    Keep::RowsBelow3 => row < 3,
                    Keep::Stay(r) => row == r && column + r < 4,
                    Keep::Wrap(r) => row == r && column + r >= 4,
                };
                if kept {
                    mask |= 1 << (16 * block + 4 * column + row);
                }
                row += 1;
            }
            column += 1;
        }
        block += 1;
    }
    mask
}

const ROW_0: u64 = select(Keep::Row(0));
const ROWS_BELOW_3: u64 = select(Keep::RowsBelow3);

/// For `ShiftRows`, row `r` moves column `c + r` to column `c`. The masks name
/// destination positions: those with `c + r < 4` read the bit `4 r` places
/// higher, the others wrap and read the bit `16 - 4 r` places lower.
const SHIFT_ROWS_STAY: [u64; 4] = [
    select(Keep::Stay(0)),
    select(Keep::Stay(1)),
    select(Keep::Stay(2)),
    select(Keep::Stay(3)),
];
const SHIFT_ROWS_WRAP: [u64; 4] = [
    select(Keep::Wrap(0)),
    select(Keep::Wrap(1)),
    select(Keep::Wrap(2)),
    select(Keep::Wrap(3)),
];

/// Transposes an 8 by 8 bit matrix held in a `u64` (bit `8 n + k` is row `n`,
/// column `k`).
#[inline]
const fn transpose8(mut x: u64) -> u64 {
    let mut t = (x ^ (x >> 7)) & 0x00AA_00AA_00AA_00AA;
    x ^= t ^ (t << 7);
    t = (x ^ (x >> 14)) & 0x0000_CCCC_0000_CCCC;
    x ^= t ^ (t << 14);
    t = (x ^ (x >> 28)) & 0x0000_0000_F0F0_F0F0;
    x ^ t ^ (t << 28)
}

/// Slices 64 bytes into bit planes.
fn to_planes(bytes: &[u8; 64]) -> Planes {
    let mut rows = [0u64; 8];
    for (row, chunk) in rows.iter_mut().zip(bytes.as_chunks::<8>().0) {
        *row = transpose8(u64::from_le_bytes(*chunk));
    }
    let mut planes = [0u64; 8];
    for (k, plane) in planes.iter_mut().enumerate() {
        for (m, row) in rows.iter().enumerate() {
            *plane |= ((row >> (8 * k)) & 0xff) << (8 * m);
        }
    }
    planes
}

/// The inverse of [`to_planes`].
fn from_planes(planes: &Planes) -> [u8; 64] {
    let mut rows = [0u64; 8];
    for (m, row) in rows.iter_mut().enumerate() {
        for (k, plane) in planes.iter().enumerate() {
            *row |= ((plane >> (8 * m)) & 0xff) << (8 * k);
        }
    }
    let mut bytes = [0u8; 64];
    for (chunk, row) in bytes.as_chunks_mut::<8>().0.iter_mut().zip(rows) {
        *chunk = transpose8(row).to_le_bytes();
    }
    bytes
}

/// The AES S-box on eight planes (`p[0]` the least significant bit), as the
/// depth-16 Boyar and Peralta circuit.
fn sbox(p: &mut Planes) {
    let (u0, u1, u2, u3, u4, u5, u6, u7) = (p[7], p[6], p[5], p[4], p[3], p[2], p[1], p[0]);
    let t1 = u0 ^ u3;
    let t2 = u0 ^ u5;
    let t3 = u0 ^ u6;
    let t4 = u3 ^ u5;
    let t5 = u4 ^ u6;
    let t6 = t1 ^ t5;
    let t7 = u1 ^ u2;
    let t8 = u7 ^ t6;
    let t9 = u7 ^ t7;
    let t10 = t6 ^ t7;
    let t11 = u1 ^ u5;
    let t12 = u2 ^ u5;
    let t13 = t3 ^ t4;
    let t14 = t6 ^ t11;
    let t15 = t5 ^ t11;
    let t16 = t5 ^ t12;
    let t17 = t9 ^ t16;
    let t18 = u3 ^ u7;
    let t19 = t7 ^ t18;
    let t20 = t1 ^ t19;
    let t21 = u6 ^ u7;
    let t22 = t7 ^ t21;
    let t23 = t2 ^ t22;
    let t24 = t2 ^ t10;
    let t25 = t20 ^ t17;
    let t26 = t3 ^ t16;
    let t27 = t1 ^ t12;
    let m1 = t13 & t6;
    let m2 = t23 & t8;
    let m3 = t14 ^ m1;
    let m4 = t19 & u7;
    let m5 = m4 ^ m1;
    let m6 = t3 & t16;
    let m7 = t22 & t9;
    let m8 = t26 ^ m6;
    let m9 = t20 & t17;
    let m10 = m9 ^ m6;
    let m11 = t1 & t15;
    let m12 = t4 & t27;
    let m13 = m12 ^ m11;
    let m14 = t2 & t10;
    let m15 = m14 ^ m11;
    let m16 = m3 ^ m2;
    let m17 = m5 ^ t24;
    let m18 = m8 ^ m7;
    let m19 = m10 ^ m15;
    let m20 = m16 ^ m13;
    let m21 = m17 ^ m15;
    let m22 = m18 ^ m13;
    let m23 = m19 ^ t25;
    let m24 = m22 ^ m23;
    let m25 = m22 & m20;
    let m26 = m21 ^ m25;
    let m27 = m20 ^ m21;
    let m28 = m23 ^ m25;
    let m29 = m28 & m27;
    let m30 = m26 & m24;
    let m31 = m20 & m23;
    let m32 = m27 & m31;
    let m33 = m27 ^ m25;
    let m34 = m21 & m22;
    let m35 = m24 & m34;
    let m36 = m24 ^ m25;
    let m37 = m21 ^ m29;
    let m38 = m32 ^ m33;
    let m39 = m23 ^ m30;
    let m40 = m35 ^ m36;
    let m41 = m38 ^ m40;
    let m42 = m37 ^ m39;
    let m43 = m37 ^ m38;
    let m44 = m39 ^ m40;
    let m45 = m42 ^ m41;
    let m46 = m44 & t6;
    let m47 = m40 & t8;
    let m48 = m39 & u7;
    let m49 = m43 & t16;
    let m50 = m38 & t9;
    let m51 = m37 & t17;
    let m52 = m42 & t15;
    let m53 = m45 & t27;
    let m54 = m41 & t10;
    let m55 = m44 & t13;
    let m56 = m40 & t23;
    let m57 = m39 & t19;
    let m58 = m43 & t3;
    let m59 = m38 & t22;
    let m60 = m37 & t20;
    let m61 = m42 & t1;
    let m62 = m45 & t4;
    let m63 = m41 & t2;
    let l0 = m61 ^ m62;
    let l1 = m50 ^ m56;
    let l2 = m46 ^ m48;
    let l3 = m47 ^ m55;
    let l4 = m54 ^ m58;
    let l5 = m49 ^ m61;
    let l6 = m62 ^ l5;
    let l7 = m46 ^ l3;
    let l8 = m51 ^ m59;
    let l9 = m52 ^ m53;
    let l10 = m53 ^ l4;
    let l11 = m60 ^ l2;
    let l12 = m48 ^ m51;
    let l13 = m50 ^ l0;
    let l14 = m52 ^ m61;
    let l15 = m55 ^ l1;
    let l16 = m56 ^ l0;
    let l17 = m57 ^ l1;
    let l18 = m58 ^ l8;
    let l19 = m63 ^ l4;
    let l20 = l0 ^ l1;
    let l21 = l1 ^ l7;
    let l22 = l3 ^ l12;
    let l23 = l18 ^ l2;
    let l24 = l15 ^ l9;
    let l25 = l6 ^ l10;
    let l26 = l7 ^ l9;
    let l27 = l8 ^ l10;
    let l28 = l11 ^ l14;
    let l29 = l11 ^ l17;
    p[7] = l6 ^ l24;
    p[6] = !(l16 ^ l26);
    p[5] = !(l19 ^ l28);
    p[4] = l6 ^ l21;
    p[3] = l20 ^ l22;
    p[2] = l25 ^ l29;
    p[1] = !(l13 ^ l27);
    p[0] = !(l6 ^ l23);
}

#[inline]
fn shift_rows(p: &mut Planes) {
    for plane in p.iter_mut() {
        let x = *plane;
        let mut out = 0;
        for row in 0..4 {
            out |= ((x >> (4 * row)) & SHIFT_ROWS_STAY[row])
                | ((x << (16 - 4 * row)) & SHIFT_ROWS_WRAP[row]);
        }
        *plane = out;
    }
}

/// Each byte takes the byte one row below it in its column (row 3 wraps).
#[inline]
const fn rotate_rows(x: u64) -> u64 {
    ((x >> 1) & ROWS_BELOW_3) | ((x & ROW_0) << 3)
}

#[inline]
fn mix_columns(p: &mut Planes) {
    // Per byte: out[r] = 2 (a[r] ^ a[r+1]) ^ (a[r] ^ a[r+1] ^ a[r+2] ^ a[r+3]) ^ a[r].
    let mut pair = [0u64; 8];
    let mut column = [0u64; 8];
    for k in 0..8 {
        let t = p[k] ^ rotate_rows(p[k]);
        pair[k] = t;
        column[k] = t ^ rotate_rows(rotate_rows(t));
    }
    // Doubling in GF(2^8): shift the planes up, folding the carry in at 0x1b.
    let carry = pair[7];
    let doubled = [
        carry,
        pair[0] ^ carry,
        pair[1],
        pair[2] ^ carry,
        pair[3] ^ carry,
        pair[4],
        pair[5],
        pair[6],
    ];
    for k in 0..8 {
        p[k] ^= doubled[k] ^ column[k];
    }
}

#[inline]
fn add_round_key(p: &mut Planes, key: &[u16]) {
    for (plane, k) in p.iter_mut().zip(key) {
        // The same sixteen key bits serve each of the four blocks.
        *plane ^= u64::from(*k) * 0x0001_0001_0001_0001;
    }
}

/// AES-256 over four blocks at once.
fn encrypt_planes(p: &mut Planes, keys: &[u16; 8 * (ROUNDS + 1)]) {
    add_round_key(p, &keys[..8]);
    for round in 1..ROUNDS {
        sbox(p);
        shift_rows(p);
        mix_columns(p);
        add_round_key(p, &keys[8 * round..8 * round + 8]);
    }
    sbox(p);
    shift_rows(p);
    add_round_key(p, &keys[8 * ROUNDS..]);
}

/// `SubWord` through the circuit, one word per call.
pub(crate) fn sub_word(word: u32) -> u32 {
    let mut bytes = [0u8; 64];
    bytes[..4].copy_from_slice(&word.to_be_bytes());
    let mut planes = to_planes(&bytes);
    sbox(&mut planes);
    let out = from_planes(&planes);
    u32::from_be_bytes([out[0], out[1], out[2], out[3]])
}

/// The FIPS 197 key expansion of a 256-bit key through `sub_word`, as the
/// fifteen round keys in byte order.
pub(crate) fn expand_with(
    key: &[u8; 32],
    mut sub_word: impl FnMut(u32) -> u32,
) -> SecretArray<u8, ROUND_KEY_BYTES> {
    const RCON: [u32; 7] = [1, 2, 4, 8, 0x10, 0x20, 0x40];
    let mut words = SecretArray::new([0u32; 4 * (ROUNDS + 1)]);
    for (word, chunk) in words.iter_mut().zip(key.as_chunks::<4>().0) {
        *word = u32::from_be_bytes(*chunk);
    }
    for i in 8..4 * (ROUNDS + 1) {
        let mut t = words[i - 1];
        if i % 8 == 0 {
            t = sub_word(t.rotate_left(8)) ^ (RCON[i / 8 - 1] << 24);
        } else if i % 8 == 4 {
            t = sub_word(t);
        }
        words[i] = words[i - 8] ^ t;
    }
    let mut bytes = SecretArray::new([0u8; ROUND_KEY_BYTES]);
    for (chunk, word) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(words.iter()) {
        *chunk = word.to_be_bytes();
    }
    bytes
}

/// The round keys of `key`, bit-sliced for [`encrypt_blocks`].
pub(crate) fn schedule(key: &[u8; 32]) -> PlaneKeys {
    from_round_bytes(&expand_with(key, sub_word))
}

fn from_round_bytes(bytes: &[u8; ROUND_KEY_BYTES]) -> PlaneKeys {
    let mut keys = SecretArray::new([0u16; 8 * (ROUNDS + 1)]);
    for (round, block) in bytes.as_chunks::<16>().0.iter().enumerate() {
        for k in 0..8 {
            let mut bits = 0u16;
            for (i, byte) in block.iter().enumerate() {
                bits |= u16::from((byte >> k) & 1) << i;
            }
            keys[8 * round + k] = bits;
        }
    }
    keys
}

/// Encrypts every block in place, four at a time.
pub(crate) fn encrypt_blocks(keys: &PlaneKeys, blocks: &mut [Block]) {
    for group in blocks.chunks_mut(4) {
        let mut bytes = [0u8; 64];
        for (slot, block) in bytes.as_chunks_mut::<16>().0.iter_mut().zip(group.iter()) {
            *slot = *block;
        }
        let mut planes = to_planes(&bytes);
        encrypt_planes(&mut planes, keys);
        let out = from_planes(&planes);
        for (block, slot) in group.iter_mut().zip(out.as_chunks::<16>().0) {
            *block = *slot;
        }
    }
}

/// Where the 32-bit counter of a counter block lives.
#[derive(Clone, Copy)]
pub(crate) enum Counter {
    /// Bytes 12 to 15, big-endian (GCM `inc32`).
    Gcm,
    /// Bytes 0 to 3, little-endian (RFC 8452).
    Siv,
}

impl Counter {
    pub(crate) fn read(self, block: &Block) -> u32 {
        match self {
            Self::Gcm => u32::from_be_bytes([block[12], block[13], block[14], block[15]]),
            Self::Siv => u32::from_le_bytes([block[0], block[1], block[2], block[3]]),
        }
    }

    pub(crate) fn write(self, block: &mut Block, counter: u32) {
        match self {
            Self::Gcm => {
                let [.., b12, b13, b14, b15] = block;
                [*b12, *b13, *b14, *b15] = counter.to_be_bytes();
            }
            Self::Siv => {
                let [b0, b1, b2, b3, ..] = block;
                [*b0, *b1, *b2, *b3] = counter.to_le_bytes();
            }
        }
    }

    /// The block `n` counters after `block`, wrapping within 32 bits.
    pub(crate) fn advance(self, block: &Block, n: u32) -> Block {
        let mut next = *block;
        self.write(&mut next, self.read(block).wrapping_add(n));
        next
    }
}

/// Exclusive-ors the key stream of consecutive counter blocks into `data`.
pub(crate) fn ctr(keys: &PlaneKeys, layout: Counter, start: &Block, data: &mut [u8]) {
    let first = layout.read(start);
    let mut produced = 0u32;
    for group in data.chunks_mut(64) {
        let mut bytes = [0u8; 64];
        for (slot, offset) in bytes.as_chunks_mut::<16>().0.iter_mut().zip(0u32..) {
            *slot = layout.advance(start, produced.wrapping_add(offset));
        }
        let mut planes = to_planes(&bytes);
        encrypt_planes(&mut planes, keys);
        let stream = from_planes(&planes);
        for (byte, key) in group.iter_mut().zip(stream) {
            *byte ^= key;
        }
        produced = produced.wrapping_add(4);
    }
    debug_assert_eq!(layout.read(start), first);
}

/// The 128-bit product of two 64-bit polynomials over GF(2), as `(low, high)`.
///
/// Each operand is split into four residue classes of bit positions, so that
/// an integer product of two classes carries only into positions the final
/// mask removes. The high half is the low half of the product of the
/// bit-reversed operands, reversed again.
pub(crate) fn clmul(a: u64, b: u64) -> (u64, u64) {
    #[inline]
    fn low(x: u64, y: u64) -> u64 {
        const M: [u64; 4] = [
            0x1111_1111_1111_1111,
            0x2222_2222_2222_2222,
            0x4444_4444_4444_4444,
            0x8888_8888_8888_8888,
        ];
        let (x0, x1, x2, x3) = (x & M[0], x & M[1], x & M[2], x & M[3]);
        let (y0, y1, y2, y3) = (y & M[0], y & M[1], y & M[2], y & M[3]);
        let z0 =
            x0.wrapping_mul(y0) ^ x1.wrapping_mul(y3) ^ x2.wrapping_mul(y2) ^ x3.wrapping_mul(y1);
        let z1 =
            x0.wrapping_mul(y1) ^ x1.wrapping_mul(y0) ^ x2.wrapping_mul(y3) ^ x3.wrapping_mul(y2);
        let z2 =
            x0.wrapping_mul(y2) ^ x1.wrapping_mul(y1) ^ x2.wrapping_mul(y0) ^ x3.wrapping_mul(y3);
        let z3 =
            x0.wrapping_mul(y3) ^ x1.wrapping_mul(y2) ^ x2.wrapping_mul(y1) ^ x3.wrapping_mul(y0);
        (z0 & M[0]) | (z1 & M[1]) | (z2 & M[2]) | (z3 & M[3])
    }
    let lo = low(a, b);
    let hi = low(a.reverse_bits(), b.reverse_bits()).reverse_bits() >> 1;
    (lo, hi)
}

/// The constant of the POLYVAL Montgomery reduction: `x^63 + x^62 + x^57`.
pub(crate) const REDUCTION: u64 = 0xC200_0000_0000_0000;

/// A 128-bit POLYVAL element as two little-endian words.
pub(crate) type Element = [u64; 2];

pub(crate) fn element(block: &Block) -> Element {
    let (words, _) = block.as_chunks::<8>();
    [u64::from_le_bytes(words[0]), u64::from_le_bytes(words[1])]
}

pub(crate) fn block_of(e: Element) -> Block {
    join(e[0].to_le_bytes(), e[1].to_le_bytes())
}

/// The block whose first eight bytes are `low` and last eight are `high`.
pub(crate) fn join(low: [u8; 8], high: [u8; 8]) -> Block {
    core::array::from_fn(|i| if i < 8 { low[i] } else { high[i - 8] })
}

/// `rest` (fewer than sixteen bytes) followed by zeros.
///
/// Built from overlapping fixed-width reads, so the cost is a few instructions
/// instead of a call to `memcpy`.
pub(crate) fn partial_block(rest: &[u8]) -> Block {
    let n = rest.len();
    let value: u128 =
        if let (Some(head), Some(last)) = (rest.first_chunk::<8>(), rest.last_chunk::<8>()) {
            u128::from(u64::from_le_bytes(*head))
                | (u128::from(u64::from_le_bytes(*last)) << (8 * (n - 8)))
        } else if let (Some(head), Some(last)) = (rest.first_chunk::<4>(), rest.last_chunk::<4>()) {
            u128::from(u32::from_le_bytes(*head))
                | (u128::from(u32::from_le_bytes(*last)) << (8 * (n - 4)))
        } else if let (Some(&first), Some(&last)) = (rest.first(), rest.last()) {
            let middle = u128::from(rest[n / 2]);
            u128::from(first) | (middle << (8 * (n / 2))) | (u128::from(last) << (8 * (n - 1)))
        } else {
            0
        };
    value.to_le_bytes()
}

/// Writes the first `rest.len()` bytes of `block` into `rest` (fewer than
/// sixteen), by the same overlapping fixed-width stores.
#[cfg_attr(
    all(
        not(any(
            target_arch = "x86_64",
            all(target_arch = "aarch64", target_endian = "little")
        )),
        not(test)
    ),
    expect(
        dead_code,
        reason = "only the hardware kernels write a partial block; the unit tests also call it"
    )
)]
pub(crate) fn put_partial(rest: &mut [u8], block: &Block) {
    let n = rest.len();
    if n >= 8 {
        if let Some(head) = rest.first_chunk_mut::<8>() {
            head.copy_from_slice(&block[..8]);
        }
        if let (Some(last), Some(source)) = (
            rest.last_chunk_mut::<8>(),
            block[n - 8..].first_chunk::<8>(),
        ) {
            *last = *source;
        }
    } else if n >= 4 {
        if let Some(head) = rest.first_chunk_mut::<4>() {
            head.copy_from_slice(&block[..4]);
        }
        if let (Some(last), Some(source)) = (
            rest.last_chunk_mut::<4>(),
            block[n - 4..].first_chunk::<4>(),
        ) {
            *last = *source;
        }
    } else {
        for (slot, byte) in rest.iter_mut().zip(block) {
            *slot = *byte;
        }
    }
}

/// The element of a block read in the opposite byte order (the GHASH view).
pub(crate) fn element_reversed(block: &Block) -> Element {
    let (words, _) = block.as_chunks::<8>();
    [u64::from_be_bytes(words[1]), u64::from_be_bytes(words[0])]
}

/// `dot(a, b) = a b x^-128` in the POLYVAL field (RFC 8452 section 3).
pub(crate) fn dot(a: Element, b: Element) -> Element {
    let (a0b0_lo, a0b0_hi) = clmul(a[0], b[0]);
    let (a1b1_lo, a1b1_hi) = clmul(a[1], b[1]);
    let (c0_lo, c0_hi) = clmul(a[0], b[1]);
    let (c1_lo, c1_hi) = clmul(a[1], b[0]);
    let p0 = a0b0_lo;
    let p1 = a0b0_hi ^ c0_lo ^ c1_lo;
    let p2 = a1b1_lo ^ c0_hi ^ c1_hi;
    let p3 = a1b1_hi;
    // Two 64-bit Montgomery steps: each cancels the lowest word with a multiple
    // of the field polynomial, whose low word is 1.
    let (l0, l1) = clmul(p0, REDUCTION);
    let n0 = p1 ^ l0;
    let n1 = p2 ^ l1 ^ p0;
    let (m0, m1) = clmul(n0, REDUCTION);
    [n1 ^ m0, p3 ^ m1 ^ n0]
}

/// Absorbs whole blocks into a POLYVAL state under key `h`: `S = dot(S ^ X, h)`.
/// With `REVERSED` each block is read byte-reversed, which turns POLYVAL into
/// GHASH under the key of [`ghash_key`].
pub(crate) fn absorb<const REVERSED: bool>(h: &Block, state: &mut Block, blocks: &[Block]) {
    let key = element(h);
    let mut s = element(state);
    for block in blocks {
        let x = if REVERSED {
            element_reversed(block)
        } else {
            element(block)
        };
        s = dot([s[0] ^ x[0], s[1] ^ x[1]], key);
    }
    *state = block_of(s);
}

/// `x * a` in the POLYVAL field.
pub(crate) fn mul_x(a: &Block) -> Block {
    let e = element(a);
    let carry = e[1] >> 63;
    let mask = 0u64.wrapping_sub(carry);
    block_of([
        (e[0] << 1) ^ (mask & 1),
        ((e[1] << 1) | (e[0] >> 63)) ^ (mask & 0xC200_0000_0000_0000),
    ])
}

/// The POLYVAL key under which byte-reversed GHASH blocks compute GHASH with
/// hash subkey `h` (RFC 8452 appendix A).
pub(crate) fn ghash_key(h: &Block) -> Block {
    let mut reversed = *h;
    reversed.reverse();
    mul_x(&reversed)
}

#[cfg(test)]
pub(crate) mod layers {
    use super::*;
    pub(crate) fn shift(bytes: &[u8; 64]) -> [u8; 64] {
        let mut p = to_planes(bytes);
        shift_rows(&mut p);
        from_planes(&p)
    }
    pub(crate) fn mix(bytes: &[u8; 64]) -> [u8; 64] {
        let mut p = to_planes(bytes);
        mix_columns(&mut p);
        from_planes(&p)
    }
    pub(crate) fn round_trip(bytes: &[u8; 64]) -> [u8; 64] {
        from_planes(&to_planes(bytes))
    }
}
