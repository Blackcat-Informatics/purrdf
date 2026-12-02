// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! RFC 7748 §5 Montgomery ladder for Curve25519.

use crate::{ct, field::Fe};

/// Multiply a Montgomery u-coordinate by the clamped scalar under RFC 7748.
///
/// Accepts noncanonical inputs and masks the high bit of the coordinate.
/// Protocols determine whether an all-zero result is acceptable.
#[must_use]
pub fn x25519(scalar: &[u8; 32], coordinate: &[u8; 32]) -> [u8; 32] {
    let mut bits = purrdf_hash::SecretArray::new(*scalar);
    bits[0] &= 0xf8;
    bits[31] = (bits[31] & 0x7f) | 0x40;
    let base = Fe::from_bytes(coordinate);
    let (mut x, mut z) = (Fe::ONE, Fe::ZERO);
    let (mut next_x, mut next_z) = (base, Fe::ONE);
    let mut previous = 0;
    for position in (0..255).rev() {
        let bit = (bits[position / 8] >> (position % 8)) & 1;
        let mask = ct::bit_mask(u64::from(previous ^ bit));
        (x, next_x) = (x.select(next_x, mask), next_x.select(x, mask));
        (z, next_z) = (z.select(next_z, mask), next_z.select(z, mask));
        previous = bit;
        let sum = x.add(z);
        let difference = x.sub(z);
        let aa = sum.square();
        let bb = difference.square();
        let delta = aa.sub(bb);
        let da = next_x.sub(next_z).mul(sum);
        let cb = next_x.add(next_z).mul(difference);
        next_x = da.add(cb).square();
        next_z = base.mul(da.sub(cb).square());
        x = aa.mul(bb);
        z = delta.mul(aa.add(Fe([121_665, 0, 0, 0, 0]).mul(delta)));
    }
    // Clamping clears bit zero, so the final conditional swap has a zero mask.
    x.mul(z.invert()).to_bytes()
}
