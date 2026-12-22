// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Indexed range reads against frozen GTS generation 2 fixtures.

use std::io;

use purrdf_gts::v2::{
    FrameField, Item, RangeAnswer, RangeContent, RangeQuery, RangeReason, RangeTarget,
    ReadCapacity, ValueName, read_range,
};

fn read<'a>(
    bytes: &[u8],
    target: RangeTarget<'a>,
    suppression: bool,
    capacity: ReadCapacity,
    mut serve: impl FnMut(usize, &mut [u8]) -> io::Result<()>,
) -> RangeAnswer<'a> {
    let length = bytes.len() as u64;
    let query = RangeQuery {
        segment_end: length,
        target,
        suppression,
    };
    read_range(length, query, capacity, |offset, buffer| {
        serve(usize::try_from(offset).unwrap(), buffer)
    })
    .unwrap()
}

fn read_file<'a>(bytes: &[u8], target: RangeTarget<'a>, suppression: bool) -> RangeAnswer<'a> {
    read(
        bytes,
        target,
        suppression,
        ReadCapacity::default(),
        |offset, into| {
            into.copy_from_slice(&bytes[offset..offset + into.len()]);
            Ok(())
        },
    )
}

#[test]
fn sparse_read_refusal_preserves_the_holder_error() {
    use purrdf_gts::v2::{ReadLabellingLimits, ReadLimits, read_range_with_limits};
    use purrdf_lex::cbor::{self, Value};

    let bytes = include_bytes!("fixtures/v2/P7/idx-charges-once.compressed-R-plus-D.bin");
    let query = RangeQuery {
        segment_end: bytes.len() as u64,
        target: RangeTarget::Graph(Some("urn:unknown")),
        suppression: false,
    };
    let mut limits = ReadLimits::default();
    limits.work.labelling_units = 8;
    limits.work.cryptographic_units = 9;
    limits.labelling = Some(ReadLabellingLimits {
        lines_per_fold: 2,
        bytes_per_read: 3,
    });
    let answer = read_range_with_limits(bytes.len() as u64, query, limits, |_, _| {
        Err(io::ErrorKind::TimedOut.into())
    })
    .unwrap();
    let mut record = Vec::new();
    answer.write_answer(&mut record).unwrap();
    let record = cbor::decode_deterministic(&record, cbor::Limits::default()).unwrap();
    let fields = record.as_array().unwrap();
    let capacity = fields[1].as_array().unwrap();
    assert_eq!(
        (
            &capacity[2],
            &capacity[3],
            &capacity[4],
            &capacity[9],
            &capacity[10]
        ),
        (
            &8_u64.into(),
            &9_u64.into(),
            &2_u64.into(),
            &3_u64.into(),
            &3_u64.into()
        )
    );
    let absent = Value::Array(vec![1_u64.into()]);
    assert_eq!(
        &fields[3..],
        &[
            2_u64.into(),
            Value::Array(vec![2_u64.into(), 15_u64.into()]),
            absent,
            Value::Array(Vec::new())
        ]
    );
    assert_eq!(answer.outcome.unwrap_err(), RangeReason::Read);
    assert_eq!(answer.read_error.unwrap().kind(), io::ErrorKind::TimedOut);
    assert_eq!(answer.charged, 11, "failed locator fetch is charged");
}

#[test]
fn sparse_budget_charges_ranges_once_and_also_charges_compressed_output() {
    let bytes = include_bytes!("fixtures/v2/P7/idx-charges-once.compressed-R-plus-D.bin");
    for limit in [514, 515] {
        let mut capacity = ReadCapacity::default();
        capacity.payload.decoded_bytes_per_read = limit;
        let mut read_bytes = [false; 1095];
        let answer = read(
            bytes,
            RangeTarget::Graph(None),
            false,
            capacity,
            |offset, into| {
                let end = offset + into.len();
                assert!(!read_bytes[offset..end].contains(&true));
                read_bytes[offset..end].fill(true);
                into.copy_from_slice(&bytes[offset..end]);
                Ok(())
            },
        );
        assert_eq!(read_bytes.into_iter().filter(|&read| read).count(), 501);
        assert_eq!(answer.charged, if limit == 514 { 501 } else { 515 });
        let policy = purrdf_gts::v2::secure::Policy::strict(&[[0; 32]], &[2]);
        let secure =
            purrdf_gts::v2::secure::Acceptance::from_sparse(&answer, policy, &[0; 32]).unwrap();
        assert_eq!(
            secure.findings[0].code,
            purrdf_gts::v2::secure::Code::AccessNotSupported
        );
        assert_eq!(
            secure.checkpoint,
            purrdf_gts::v2::secure::Checkpoint::NotEvaluated
        );
        if limit == 514 {
            assert_eq!(answer.outcome.unwrap_err(), RangeReason::Capacity);
        } else {
            let RangeContent::Graph(graph) = answer.outcome.unwrap() else {
                panic!("the index selects the default graph");
            };
            assert_eq!(graph.rows.len(), 1);
            assert_eq!(graph.rows[0].position, 2);
        }
    }
}

#[test]
fn sparse_suppression_hides_rows_and_refuses_when_it_needs_a_value() {
    let bytes = include_bytes!("fixtures/v2/P7/idx-suppress.true.bin");
    let target = RangeTarget::Graph(None);
    let answer = read_file(bytes, target, true);
    assert_sparse_record(
        &answer,
        concat!(
            "8b1a040000001a040000001b00000100000000001b0000010000000000",
            "1a040000001b00000010000000001a04000000",
            "1b00000020000000001b00000020000000001b0000002000000000038319052582018101f5",
            "0181018202830019019e820204828502810100f48202028502810101f4820201"
        ),
    );
    let RangeContent::Graph(graph) = answer.outcome.unwrap() else {
        panic!("the index selects the default graph");
    };
    let visible: Vec<_> = graph.rows.iter().map(|row| row.visible).collect();
    assert_eq!(visible, [Some(false), Some(true)]);

    let bytes = include_bytes!("fixtures/v2/P7/idx-suppress-by-reference.true.bin");
    assert_eq!(
        read_file(bytes, target, true).outcome.unwrap_err(),
        RangeReason::Value
    );
    let RangeContent::Graph(graph) = read_file(bytes, target, false).outcome.unwrap() else {
        panic!("disabling suppression leaves the plain row readable");
    };
    assert_eq!(graph.rows.len(), 1);
    assert_eq!(graph.rows[0].visible, None);

    let bytes = include_bytes!("fixtures/v2/P7/idx-suppress-by-reference.literal-ref-file.bin");
    let RangeContent::Graph(graph) = read_file(bytes, target, true).outcome.unwrap() else {
        panic!("the default graph can carry a value by reference");
    };
    assert_eq!(graph.rows.len(), 1);
    assert!(graph.rows[0].by_reference);
    assert_eq!(graph.rows[0].visible, Some(true));
}

#[test]
fn sparse_unit_lookup_verifies_the_claimed_pack_member() {
    let bytes = include_bytes!("fixtures/v2/P7/idx-unit-pack.bin");
    let digest = [
        0x9d, 0x03, 0xbc, 0xac, 0x13, 0xcc, 0x8d, 0x71, 0x59, 0x0f, 0xa1, 0xa4, 0x63, 0x0b, 0x0b,
        0x75, 0xbc, 0x53, 0x62, 0xb1, 0xcc, 0x55, 0xf8, 0xc4, 0xa1, 0x28, 0xc4, 0x8c, 0xb6, 0xc2,
        0x15, 0x6b,
    ];
    let answer = read_file(bytes, RangeTarget::Unit(&digest), false);
    assert_sparse_record(
        &answer,
        concat!(
            "8b1a040000001a040000001b00000100000000001b0000010000000000",
            "1a040000001b00000010000000001a04000000",
            "1b00000020000000001b00000020000000001b000000200000000003831904d382025820",
            "9d03bcac13cc8d71590fa1a4630b0b75bc5362b1cc55f8c4a128c48cb6c2156b",
            "f40181018202830019012882020281850182020100f48101"
        ),
    );
    let RangeContent::Units(units) = answer.outcome.unwrap() else {
        panic!("the index selects a pack member");
    };
    let [unit] = units.as_slice() else {
        panic!("only one member identifies the requested unit");
    };
    assert_eq!((unit.position, unit.member), (1, Some(1)));
    assert_eq!(ValueName::of(&unit.bytes).digest, digest);
}

fn assert_sparse_record(answer: &RangeAnswer<'_>, frozen_fields: &str) {
    let mut record = Vec::new();
    answer.write_answer(&mut record).unwrap();
    // The fixtures declare reader registry one. Check this reader's
    // registry separately and compare every other field byte for byte.
    assert_eq!(&record[..2], &[0x87, 3]);
    assert_eq!(
        &record[2..],
        purrdf_hash::hex::decode(frozen_fields).unwrap()
    );
}

#[test]
fn sparse_unit_lookup_rejects_a_chunk_with_no_body() {
    let bytes = include_bytes!("fixtures/v2/P7/idx-chunk-empty.bin");
    let digest = ValueName::of(b"").digest;
    let answer = read_file(bytes, RangeTarget::Unit(&digest), false);
    assert_eq!(answer.outcome.unwrap_err(), RangeReason::Payload);
    assert_eq!(answer.scope.unwrap().frame_count, Some(2));
}

#[test]
fn sparse_unit_lookup_validates_the_storage_head_of_a_nonmatching_unit() {
    let fixture = include_bytes!("fixtures/v2/P7/idx-unit-chunk.first-frame.bin");
    let target = RangeTarget::Unit(&[0; 32]);
    let RangeContent::Units(units) = read_file(fixture, target, false).outcome.unwrap() else {
        panic!("the absent digest selects no unit");
    };
    assert!(units.is_empty());

    let opener = Item::first(fixture).unwrap().unwrap();
    let item = Item::first(&fixture[opener.bytes().len()..])
        .unwrap()
        .unwrap();
    let frame = item.frame().unwrap().unwrap();
    let storage = frame.field(FrameField::Storage);
    assert_eq!(storage, [0x81, 1]);
    let offset = storage.as_ptr() as usize - fixture.as_ptr() as usize;
    let mut invalid = *fixture;
    invalid[offset + 1] = 0;
    assert_eq!(
        read_file(&invalid, target, false).outcome.unwrap_err(),
        RangeReason::Payload
    );
}
