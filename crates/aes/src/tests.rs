// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The portable kernels against bit-serial definitions written from the
//! specifications, and the block cipher against the FIPS 197 example on every
//! path the processor runs.

use purrdf_hash::Backend as _;
use purrdf_testkit::rng::SplitMix64;

use crate::Block;
use crate::backend::Backend;
use crate::engine::Keys;
use crate::soft;

/// GF(2^8) multiplication modulo `x^8 + x^4 + x^3 + x + 1`, by shift and add.
fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut product = 0;
    while b != 0 {
        if b & 1 != 0 {
            product ^= a;
        }
        let carry = a & 0x80 != 0;
        a <<= 1;
        if carry {
            a ^= 0x1b;
        }
        b >>= 1;
    }
    product
}

/// The FIPS 197 S-box by definition: inversion, then the affine map.
fn reference_sbox(x: u8) -> u8 {
    let inverse = if x == 0 {
        0
    } else {
        (1..=255u8)
            .find(|&c| gf_mul(x, c) == 1)
            .expect("every nonzero element inverts")
    };
    inverse
        ^ inverse.rotate_left(1)
        ^ inverse.rotate_left(2)
        ^ inverse.rotate_left(3)
        ^ inverse.rotate_left(4)
        ^ 0x63
}

/// The circuit S-box on every byte.
///
/// Protects the portable cipher's only nonlinear component: a mistyped gate
/// corrupts a few inputs and no spot check finds it.
#[test]
fn bit_sliced_sbox_equals_the_field_definition_for_every_byte() {
    for base in (0..=255u8).step_by(4) {
        let bytes = [base, base + 1, base + 2, base + 3];
        let got = soft::sub_word(u32::from_be_bytes(bytes));
        let want = bytes.map(reference_sbox);
        assert_eq!(got.to_be_bytes(), want, "S-box differs on {bytes:?}");
    }
}

fn xor(a: Block, b: Block) -> Block {
    core::array::from_fn(|i| a[i] ^ b[i])
}

/// `a * b` modulo the POLYVAL polynomial, bit by bit (RFC 8452 section 3).
fn polyval_mul(a: Block, b: Block) -> Block {
    let a = u128::from_le_bytes(a);
    let mut b = u128::from_le_bytes(b);
    let mut result = 0u128;
    let mut shifted = a;
    for _ in 0..128 {
        if b & 1 != 0 {
            result ^= shifted;
        }
        b >>= 1;
        let carry = shifted >> 127;
        shifted <<= 1;
        if carry != 0 {
            shifted ^= (1 << 127) | (1 << 126) | (1 << 121) | 1;
        }
    }
    result.to_le_bytes()
}

/// Division by `x` in the POLYVAL field.
fn divide_by_x(a: Block) -> Block {
    let a = u128::from_le_bytes(a);
    let odd = a & 1 != 0;
    let mut r = a >> 1;
    if odd {
        r ^= 0xE1 << 120;
    }
    r.to_le_bytes()
}

fn spec_dot(a: Block, b: Block) -> Block {
    let mut product = polyval_mul(a, b);
    for _ in 0..128 {
        product = divide_by_x(product);
    }
    product
}

fn random_block(rng: &mut SplitMix64) -> Block {
    soft::join(rng.next_u64().to_le_bytes(), rng.next_u64().to_le_bytes())
}

/// `dot(a, b) = a b x^-128` is the operation every POLYVAL and GHASH block
/// goes through; the Montgomery reduction constants are easy to get subtly
/// wrong, and a wrong one passes any test that does not multiply random
/// operands.
#[test]
fn portable_dot_equals_the_bit_serial_definition() {
    let mut rng = SplitMix64::new(0xA3E5);
    for _ in 0..64 {
        let (a, b) = (random_block(&mut rng), random_block(&mut rng));
        let got = soft::block_of(soft::dot(soft::element(&a), soft::element(&b)));
        assert_eq!(got, spec_dot(a, b));
    }
}

/// GHASH by NIST SP 800-38D algorithm 1, bit by bit.
fn spec_ghash(h: Block, blocks: &[Block]) -> Block {
    let h = u128::from_be_bytes(h);
    let mut y = 0u128;
    for block in blocks {
        let x = y ^ u128::from_be_bytes(*block);
        let mut z = 0u128;
        let mut v = h;
        for i in 0..128 {
            if (x >> (127 - i)) & 1 != 0 {
                z ^= v;
            }
            let lsb = v & 1 != 0;
            v >>= 1;
            if lsb {
                v ^= 0xE1 << 120;
            }
        }
        y = z;
    }
    y.to_be_bytes()
}

/// GHASH is computed as POLYVAL on byte-reversed blocks; the transformed key is
/// what makes that identity hold, and only a random-operand comparison against
/// the standard's own multiplication proves it.
#[test]
fn ghash_through_polyval_equals_the_standard_definition() {
    let mut rng = SplitMix64::new(0x6C41);
    for count in [1usize, 2, 5, 9] {
        let h = random_block(&mut rng);
        let blocks: Vec<Block> = (0..count).map(|_| random_block(&mut rng)).collect();
        let mut state = [0u8; 16];
        soft::absorb::<true>(&soft::ghash_key(&h), &mut state, &blocks);
        state.reverse();
        assert_eq!(state, spec_ghash(h, &blocks));
    }
}

/// The FIPS 197 appendix C.3 example, on every path this processor runs, so a
/// hardware key schedule or round order that differs from the portable one
/// fails here.
#[test]
fn fips_197_aes_256_example_on_every_available_path() {
    let key: [u8; 32] = core::array::from_fn(|i| u8::try_from(i).unwrap());
    let plain: Block = core::array::from_fn(|i| u8::try_from(i * 0x11).unwrap());
    let want: Block = [
        0x8e, 0xa2, 0xb7, 0xca, 0x51, 0x67, 0x45, 0xbf, 0xea, 0xfc, 0x49, 0x90, 0x4b, 0x49, 0x60,
        0x89,
    ];
    for backend in Backend::all_available() {
        let keys = Keys::new(backend.engine().unwrap(), &key);
        assert_eq!(keys.encrypt_block(&plain), want, "{}", backend.name());
        // A neighbouring input must not collide with the example.
        assert_ne!(keys.encrypt_block(&xor(plain, [1; 16])), want);
    }
}

/// `ShiftRows` and `MixColumns` act on the packed planes through masks and
/// shifts that are easy to point at the wrong bits; a byte-wise definition over
/// random state of four blocks pins every bit position.
#[test]
fn bit_sliced_rounds_equal_their_byte_definitions() {
    let mut rng = SplitMix64::new(5);
    let mut bytes = [0u8; 64];
    for chunk in bytes.chunks_mut(8) {
        chunk.copy_from_slice(&rng.next_u64().to_le_bytes());
    }
    assert_eq!(soft::layers::round_trip(&bytes), bytes, "round trip");
    let mut want = bytes;
    for b in 0..4 {
        for c in 0..4 {
            for r in 0..4 {
                want[16 * b + 4 * c + r] = bytes[16 * b + 4 * ((c + r) % 4) + r];
            }
        }
    }
    assert_eq!(soft::layers::shift(&bytes), want, "shift rows");
    let mut want = bytes;
    for b in 0..4 {
        for c in 0..4 {
            let col: [u8; 4] = core::array::from_fn(|r| bytes[16 * b + 4 * c + r]);
            for r in 0..4 {
                want[16 * b + 4 * c + r] = gf_mul(2, col[r])
                    ^ gf_mul(3, col[(r + 1) % 4])
                    ^ col[(r + 2) % 4]
                    ^ col[(r + 3) % 4];
            }
        }
    }
    assert_eq!(soft::layers::mix(&bytes), want, "mix columns");
}

/// The partial-block reads and writes use overlapping fixed-width accesses
/// whose shifts differ for every length; each length from empty to a full
/// block is compared with a byte loop, and a neighbouring length must not
/// disturb bytes beyond its own.
#[test]
fn partial_blocks_round_trip_for_every_length() {
    let source: Vec<u8> = (1..=16).collect();
    for n in 0..16 {
        let block = soft::partial_block(&source[..n]);
        let want: Block = core::array::from_fn(|i| if i < n { source[i] } else { 0 });
        assert_eq!(block, want, "read of {n} bytes");
        let mut sink = [0xEEu8; 16];
        soft::put_partial(&mut sink[..n], &[0xAA; 16].map(|b: u8| b ^ 0x0F));
        assert!(sink[..n].iter().all(|&b| b == 0xA5), "write of {n} bytes");
        assert!(sink[n..].iter().all(|&b| b == 0xEE), "write of {n} overran");
    }
}

/// SP 800-38D carries the associated-data length in a 64-bit count of bits, so
/// the longest permitted associated data is the one whose bit length is still
/// representable: one byte more is refused, and the bound itself converts to
/// bits without overflow.
#[test]
fn gcm_associated_data_bound_is_the_longest_whose_bit_length_fits() {
    use crate::{Aes256Gcm, gcm};
    assert!(Aes256Gcm::A_MAX.checked_mul(8).is_some());
    assert!((Aes256Gcm::A_MAX + 1).checked_mul(8).is_none());
    assert!(gcm::check_lengths(Aes256Gcm::A_MAX, 0).is_ok());
    assert!(gcm::check_lengths(Aes256Gcm::A_MAX + 1, 0).is_err());
}

/// `Error::Length` is the refusal of an oversized message, so each mode's
/// check accepts the bound itself and refuses one byte past it, for the text
/// and for the associated data, without allocating either.
#[test]
fn length_check_accepts_each_bound_and_refuses_one_past_it() {
    use crate::{Aes256Gcm, Aes256GcmSiv, gcm, siv};
    assert!(gcm::check_lengths(0, Aes256Gcm::P_MAX).is_ok());
    assert!(gcm::check_lengths(0, Aes256Gcm::P_MAX + 1).is_err());
    assert!(siv::check_lengths(0, Aes256GcmSiv::P_MAX).is_ok());
    assert!(siv::check_lengths(0, Aes256GcmSiv::P_MAX + 1).is_err());
    assert!(siv::check_lengths(Aes256GcmSiv::A_MAX, 0).is_ok());
    assert!(siv::check_lengths(Aes256GcmSiv::A_MAX + 1, 0).is_err());
}
