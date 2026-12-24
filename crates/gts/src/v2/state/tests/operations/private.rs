// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Rebuild the public frame around the selected private page, preserving
//! all bytes outside its payload, digest and identifier.
use super::super::{Bank, Ledger, epoch, meter};
use crate::v2::state::slot::Extents;

pub(super) fn damage(input: &mut [u8], base: &Extents, ledger: &mut Ledger, padding: bool) {
    let slot = base.get(Bank::One, 0).unwrap();
    let opener = &base.opener;
    let mut key = epoch(ledger);
    let stored = if padding {
        let (_, mut plain) = slot
            .open(input, opener, &mut Some(&mut key), 72, &mut meter())
            .unwrap()
            .unwrap();
        plain.0.resize(256, 0);
        plain.0[255] = 1;
        let mut entropy = || Ok([0x49; 32]);
        key.reserve(1, &mut entropy)
            .unwrap()
            .seal(opener, slot.content(input).unwrap(), &plain.0, &mut meter())
            .unwrap()
    } else {
        let mut stored = slot
            .verify(input, opener, &mut meter())
            .unwrap()
            .unwrap()
            .stored
            .to_vec();
        stored[32 + 256] ^= 1;
        stored
    };
    let parts = slot.prepare(input, &stored, opener, &mut meter()).unwrap();
    for (at, bytes) in parts.ranges(slot) {
        input[at..at + bytes.len()].copy_from_slice(bytes);
    }
    assert!(slot.verify(input, opener, &mut meter()).unwrap().is_some());
    if padding {
        let (_, padded) = slot
            .open(input, opener, &mut Some(&mut key), 256, &mut meter())
            .unwrap()
            .unwrap();
        assert_eq!(padded.0[255], 1);
    }
    assert!(
        slot.open(input, opener, &mut Some(&mut key), 72, &mut meter())
            .unwrap()
            .is_none()
    );
}
