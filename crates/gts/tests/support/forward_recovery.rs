// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Shared inputs for forward recovery qualification.

use purrdf_gts::v2::SegmentWriter;

pub(super) fn segment() -> Vec<u8> {
    let mut writer = SegmentWriter::new(Vec::new()).expect("a segment opens");
    writer.add_blob(b"payload", None).expect("the blob appends");
    writer.add_commit().expect("the commit appends");
    writer.into_inner()
}

pub(super) fn noise(length: usize) -> Vec<u8> {
    purrdf_testkit::rng::splitmix64_bytes(length, 0x1941_c0de_5eed_0001)
}

pub(super) fn repeated_items(whole: &[u8], length: usize) -> Vec<(String, Vec<u8>)> {
    let opener = &whole[..11];
    let mut cases: Vec<_> = [
        0x00_u8, 0x01, 0x40, 0x60, 0x80, 0x81, 0x9f, 0xa0, 0xc0, 0xf6, 0xff,
    ]
    .into_iter()
    .map(|byte| {
        let mut input = opener.to_vec();
        input.extend(std::iter::repeat_n(byte, length));
        (format!("opener then {byte:#04x}"), input)
    })
    .collect();
    let mut zeros = whole.to_vec();
    zeros.extend(std::iter::repeat_n(0_u8, length));
    cases.push(("segment then zeros".into(), zeros));
    cases
}
