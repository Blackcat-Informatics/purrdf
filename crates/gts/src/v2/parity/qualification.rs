// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P5 field and shard observations using the native encoder and repair path.

use super::{DATA_COLUMNS, GEOMETRY_ONE, Geometry, PARITY_ROWS, ParityClaim, Recorder, field};
use purrdf_hash::{hex, sha2::Sha256};
use purrdf_lex::json::Value;

const TABLES: &str = "P5/gf-tables.json";
const MATRIX: &str = "P5/parity-matrix.json";
const EXAMPLE: &str = "P5/gf-toy.json";

pub(in crate::v2) const ENTRIES: [&str; 3] = [TABLES, MATRIX, EXAMPLE];

fn encoded(bytes: &[u8]) -> Value {
    Value::String(hex::encode(bytes))
}

fn tables() -> Value {
    let mut power = 1;
    let powers = [(); 255].map(|()| {
        let current = power;
        power = field::multiply(power, 2);
        current
    });
    let mut table = Sha256::new();
    let mut length = 0_u64;
    for left in 0..=u8::MAX {
        let row: [u8; 256] = std::array::from_fn(|right| field::multiply(left, right as u8));
        table.update(&row);
        length += row.len() as u64;
    }
    Value::object([
        ("exp", encoded(&powers)),
        ("product_table_sha256", encoded(&table.finalize())),
        ("product_table_len", Value::from(length)),
    ])
}

fn matrix(rows: usize, columns: usize, map: impl Fn(u8) -> Value) -> Value {
    Value::array((0..rows).map(|row| {
        Value::array((0..columns).map(|column| map(field::matrix_coefficient(row, column))))
    }))
}

// Pad each example column to a native shard. The byte positions are
// independent, so the example occupies the leading lanes of each shard.
fn example(given: &Value) -> Value {
    assert_eq!(given["field_polynomial"].as_str(), Some("11d"));
    let codes = |key: &str| {
        given[key]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| {
                let mut byte = [0];
                assert_eq!(hex::decode_to_slice(v.as_str().unwrap(), &mut byte), Ok(1));
                byte[0]
            })
            .collect::<Vec<_>>()
    };
    let rows = codes("x");
    let columns = codes("y");
    assert_eq!(rows, [255, 254]);
    assert_eq!(columns, [0, 1, 2]);
    let shards = given["data_shards"].as_array().unwrap();
    assert_eq!(shards.len(), columns.len());
    let width = hex::decode(shards[0].as_str().unwrap()).unwrap().len();
    let size = Geometry::for_span(0, 1).unwrap().shard_bytes;
    let mut span = vec![0; shards.len() * size];
    for (column, shard) in span.chunks_exact_mut(size).zip(shards) {
        column[..width].copy_from_slice(&hex::decode(shard.as_str().unwrap()).unwrap());
    }
    let mut recorder = Recorder::new_closing().unwrap();
    recorder.record(&span).unwrap();
    let frame = recorder.finish_closing().unwrap().unwrap();
    let geometry = Geometry::for_span(frame.first, frame.end).unwrap();
    assert_eq!(geometry.shard_bytes, size);
    let claim = ParityClaim {
        geometry: GEOMETRY_ONE,
        first: frame.first,
        end: frame.end,
        anchor: [0; 32],
        table_digest: frame.table,
    };
    let table = claim
        .read_table(&frame.payload, geometry, &[0; 32])
        .unwrap();
    let erased: Vec<_> = given["erased"]
        .as_array()
        .unwrap()
        .iter()
        .map(|index| usize::try_from(index.as_u64().unwrap()).unwrap())
        .collect();
    assert_eq!(erased.len(), rows.len());
    for &index in &erased {
        span[index * size..][..size].fill(0);
    }
    let solution = table
        .solve_shards(&span, |i| erased.contains(&i))
        .unwrap()
        .unwrap();
    assert!(solution.solved_digests_match);
    assert!(solution.data.iter().map(|p| p.index).eq(erased));
    let solved = Value::array(
        solution
            .data
            .iter()
            .map(|patch| encoded(&patch.bytes[..width])),
    );
    Value::object([
        ("rows", matrix(rows.len(), columns.len(), |b| encoded(&[b]))),
        ("P0", encoded(&table.parity[..width])),
        ("P1", encoded(&table.parity[size..][..width])),
        ("solved", solved),
    ])
}

pub(in crate::v2) fn observe(entry: &str, case: &Value) -> Value {
    match entry {
        TABLES => tables(),
        MATRIX => Value::object([(
            "rows",
            matrix(PARITY_ROWS, DATA_COLUMNS, |b| Value::from(u64::from(b))),
        )]),
        EXAMPLE => example(&case["given"]),
        _ => panic!("unknown P5 field operation {entry}"),
    }
}

fn frame_claim(input: &[u8], offset: usize) -> (ParityClaim, &[u8]) {
    use crate::v2::{FrameField, Item};
    let frame = Item::first(&input[offset..])
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap();
    let claim = ParityClaim::read(&mut frame.read_field(FrameField::Content)).unwrap();
    (
        claim,
        frame.read_field(FrameField::Payload).bytes().unwrap(),
    )
}

pub(in crate::v2) fn span_first(input: &[u8], offset: usize) -> u64 {
    frame_claim(input, offset).0.first
}

// P5 §6.5. Check the physical table against the closing encoder on this
// span before reporting the sizes. The digest count excludes CBOR heads.
pub(in crate::v2) fn span(input: &[u8], offset: usize) -> Value {
    use crate::v2::{Header, Item};
    let header = Header::decode(Item::first(input).unwrap().unwrap()).unwrap();
    let opener = header.identifier().unwrap();
    let mut recorder = Recorder::new_closing().unwrap();
    recorder.set_opener(opener);
    recorder.record(&input[..offset]).unwrap();
    let encoded = recorder.finish_closing().unwrap().unwrap();
    let (claim, payload) = frame_claim(input, offset);
    assert_eq!(claim.geometry, GEOMETRY_ONE);
    assert_eq!((claim.first, claim.end), (encoded.first, encoded.end));
    assert_eq!(claim.table_digest, encoded.table);
    assert_eq!(payload, encoded.payload);
    let geometry = Geometry::for_span(claim.first, claim.end).unwrap();
    let table = claim.read_table(payload, geometry, &opener).unwrap();
    let count = table.geometry.data_shards;
    Value::object([
        ("z", Value::from(table.geometry.shard_bytes)),
        ("N", Value::from(count)),
        ("D", Value::from(count.div_ceil(DATA_COLUMNS))),
        ("payload_length", Value::from(payload.len())),
        (
            "digest_table_bytes",
            Value::from(count * super::SHARD_DIGEST_BYTES),
        ),
        ("parity_bytes", Value::from(table.parity.len())),
        (
            "span",
            Value::array([claim.first, claim.end].map(Value::from)),
        ),
    ])
}
