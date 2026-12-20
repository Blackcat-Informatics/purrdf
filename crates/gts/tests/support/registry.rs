// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use super::fixture_v2::{FrameField, FrameType, Header, Item, Range};
use purrdf_lex::cbor::{self, Value, head};

/// Rebase a single uncompressed test segment onto a future registry, preserving the
/// shape of its unknown values and the prefix claims of its commits and indexes.
pub(super) fn future_segment(original: &[u8]) -> Vec<u8> {
    linked_segment(original, 4)
}

/// Link a sample's frame bodies to a current or unknown future opener.
pub(super) fn linked_segment(original: &[u8], version: u8) -> Vec<u8> {
    assert!(matches!(version, 3 | 4));
    let registry = core::num::NonZeroU64::new(u64::from(version)).unwrap();
    let opener = Item::first(original).unwrap().unwrap();
    let mut bytes = opener.bytes().to_vec();
    bytes[3] = version;
    let mut previous = Header::decode(Item::first(&bytes).unwrap().unwrap())
        .unwrap()
        .identifier()
        .unwrap();
    let mut range = Range::new(&previous);
    let mut rest = &original[opener.bytes().len()..];
    while let Some(item) = Item::first(rest).unwrap() {
        rest = &rest[item.bytes().len()..];
        let at = bytes.len();
        bytes.extend_from_slice(item.bytes());
        let part = &mut bytes[at..];
        let Some(frame) = item.frame().unwrap() else {
            continue;
        };
        let kind = frame.field(FrameField::FrameType);
        let span = |field: &[u8]| {
            let start = field.as_ptr().addr() - item.bytes().as_ptr().addr();
            start..start + field.len()
        };
        if kind == [FrameType::Commit as u8] || kind == [FrameType::Index as u8] {
            let end = span(frame.field(FrameField::Content)).end;
            let claim = if kind == [FrameType::Index as u8] {
                previous
            } else {
                range.root()
            };
            part[end - 32..end].copy_from_slice(&claim);
        }
        if kind == [FrameType::Index as u8] {
            assert_eq!(frame.field(FrameField::Storage), [0x81, 1]);
            let original = head::read_bytes(&mut frame.field(FrameField::Payload)).unwrap();
            let mut table = cbor::decode(original, cbor::Limits::default()).unwrap();
            let Value::Array(fields) = &mut table else {
                panic!("expected index table")
            };
            fields[3] = Value::Bytes(range.root().to_vec());
            let payload = cbor::encode(&table);
            part[span(original)].copy_from_slice(&payload);
            let digest = purrdf_hash::blake3::derive_key("gts2 payload", &payload);
            let end = span(frame.field(FrameField::PayloadDigest)).end;
            part[end - 32..end].copy_from_slice(&digest);
        }
        let next = Item::first(part)
            .unwrap()
            .unwrap()
            .frame()
            .unwrap()
            .unwrap()
            .check_link(&previous, None, registry);
        if let Some(id) = next.computed_identifier {
            let end = span(frame.field(FrameField::Identifier)).end;
            part[end - 32..end].copy_from_slice(&id);
        }
        if frame.field(FrameField::Transparent) != [0xf5] {
            previous = next.computed_identifier.or(next.stored_identifier).unwrap();
            range.append(&previous).unwrap();
        }
    }
    bytes
}
