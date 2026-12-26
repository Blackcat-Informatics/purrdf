// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Fixed state layouts: compiled field access, masked writes, refusals that
//! preserve the image, pinned identities and epochs. The byte fixtures are
//! published as hex goldens under `tests/golden/`.

use purrdf_layout::{
    AccessError, DictionarySpec, EntrySpec, Epoch, FieldSpec, InstanceId, KindSpec, Layout,
    LayoutError, LayoutSpec, Occupant, PhysicalSpec, PlacementSpec, RecordSpec, RegionSpec,
    SchemaSpec, SharedLayout, Span, StateImage, TableSpec, Value,
};

use purrdf_testkit::text::hex_dump;

const INSTANCE: InstanceId = InstanceId(*b"example-instance");

fn place(field: u32, bit_offset: u64, stride_bits: u64) -> PlacementSpec {
    PlacementSpec {
        field,
        bit_offset,
        stride_bits,
        big_endian: false,
    }
}

/// `count` little-endian `i16` temperatures and `u16` exposures, stored as
/// interleaved pairs, followed by a presence bitmap for temperature.
fn pairs_spec(count: u64) -> LayoutSpec {
    LayoutSpec {
        schema: SchemaSpec {
            fields: vec![
                FieldSpec::new(
                    1,
                    "temperature".to_owned(),
                    KindSpec::Signed { bits: 16 },
                    Some(count),
                ),
                FieldSpec::new(
                    2,
                    "exposure".to_owned(),
                    KindSpec::Unsigned { bits: 16 },
                    Some(count),
                ),
                FieldSpec::new(
                    3,
                    "temperature-present".to_owned(),
                    KindSpec::Presence { of: 1 },
                    Some(count),
                ),
            ],
            records: vec![RecordSpec {
                id: 10,
                name: "reading".to_owned(),
                members: vec![1, 2],
            }],
            dictionaries: vec![],
            tables: vec![],
        },
        physical: PhysicalSpec {
            size: count * 4 + count.div_ceil(8),
            placements: vec![place(1, 0, 32), place(2, 16, 32), place(3, count * 32, 0)],
            reserved: vec![],
        },
    }
}

/// A thousand two-bit status codes, a sixteen-bit counter after them and a
/// reserved tail, in 256 bytes.
fn status_spec() -> LayoutSpec {
    let names = ["idle", "run", "wait", "fault"];
    LayoutSpec {
        schema: SchemaSpec {
            fields: vec![
                FieldSpec::new(
                    1,
                    "status".to_owned(),
                    KindSpec::Enum {
                        bits: 2,
                        dictionary: 1,
                    },
                    Some(1000),
                ),
                FieldSpec::new(
                    2,
                    "counter".to_owned(),
                    KindSpec::Unsigned { bits: 16 },
                    None,
                ),
            ],
            records: vec![],
            dictionaries: vec![DictionarySpec {
                id: 1,
                name: "state".to_owned(),
                entries: (0..4)
                    .map(|code| EntrySpec {
                        code,
                        name: names[code as usize].to_owned(),
                    })
                    .collect(),
            }],
            tables: vec![],
        },
        physical: PhysicalSpec {
            size: 256,
            placements: vec![place(1, 0, 0), place(2, 2000, 0)],
            reserved: vec![RegionSpec {
                bit_offset: 2016,
                bits: 32,
            }],
        },
    }
}

fn compile(spec: LayoutSpec) -> SharedLayout {
    Layout::compile_shared(spec).expect("the declaration compiles")
}

/// The pair fixture is exactly 132 bytes. Changing slot 7's exposure from
/// 44 to 46 changes bytes 30 and 31 only, and a present zero temperature
/// differs from an absent one in the image and after reopening it.
#[test]
fn pairs_pack_into_132_bytes_and_slot_seven_changes_only_its_exposure() {
    let layout = compile(pairs_spec(32));
    assert_eq!(layout.size(), 132);
    let temperature = layout.field(1).expect("declared");
    let exposure = layout.field(2).expect("declared");
    let span = layout.span(exposure, 7).expect("in range");
    assert_eq!(
        span,
        Span {
            bit_offset: 240,
            bits: 16
        }
    );
    assert_eq!(span.byte_range(), 30..32);

    let mut image = StateImage::new(SharedLayout::clone(&layout), INSTANCE).expect("allocated");
    for slot in 0..32_u64 {
        let reading = i64::try_from(slot).expect("small") * 10 - 150;
        image
            .write(temperature, slot, Some(Value::Signed(reading)))
            .expect("in domain");
        image
            .write(exposure, slot, Some(Value::Unsigned(slot + 37)))
            .expect("in domain");
    }
    image
        .write(temperature, 3, Some(Value::Signed(0)))
        .expect("zero is present");
    image.write(temperature, 4, None).expect("governed field");
    let before = image.as_bytes().to_vec();
    assert_eq!(before[30..32], [44, 0]);
    purrdf_testkit::assert_golden!("layout_pairs_132.hex", &hex_dump(&before));

    image
        .write(exposure, 7, Some(Value::Unsigned(46)))
        .expect("in domain");
    let after = image.as_bytes();
    assert_eq!(after[30..32], [46, 0]);
    let changed: Vec<usize> = (0..132).filter(|at| before[*at] != after[*at]).collect();
    assert_eq!(changed, [30]);

    let reopened = StateImage::open(SharedLayout::clone(&layout), image.epoch(), after.to_vec())
        .expect("canonical");
    assert_eq!(
        reopened.read(temperature, 3).expect("readable"),
        Some(Value::Signed(0))
    );
    assert_eq!(reopened.read(temperature, 4).expect("readable"), None);
    assert_eq!(
        reopened.read(exposure, 4).expect("readable"),
        Some(Value::Unsigned(41))
    );
    // Slot 3 is present-zero and slot 4 absent: the only difference between
    // them is the presence bit, which is bit 3 of byte 128 for slot 3.
    assert_eq!(after[128] & 0b0001_1000, 0b0000_1000);
    assert_eq!(after[12..14], [0, 0]);
    assert_eq!(after[16..18], [0, 0]);
}

/// The value bits of an absent element must be zero: reopening an image
/// whose absent temperature has a set bit is refused, and the same bytes
/// with the presence bit set open as a present value.
#[test]
fn an_absent_element_with_value_bits_is_not_canonical() {
    let layout = compile(pairs_spec(32));
    let temperature = layout.field(1).expect("declared");
    let mut bytes = vec![0_u8; 132];
    bytes[16] = 1;
    let epoch = Epoch {
        instance: INSTANCE,
        sequence: 0,
    };
    let refused = StateImage::open(SharedLayout::clone(&layout), epoch, bytes.clone());
    assert!(matches!(
        refused,
        Err(AccessError::Noncanonical { bit: 128 })
    ));
    bytes[128] = 1 << 4;
    let image = StateImage::open(layout, epoch, bytes).expect("present value");
    assert_eq!(
        image.read(temperature, 4).expect("readable"),
        Some(Value::Signed(1))
    );
}

/// Writing status entry 257 touches bits 2 and 3 of byte 64 only: the byte
/// changes from f3 to f7, while the neighbouring entries, the counter, the
/// reserved tail and every other byte keep their bits.
#[test]
fn a_two_bit_status_write_masks_one_byte() {
    let layout = compile(status_spec());
    let status = layout.field(1).expect("declared");
    let counter = layout.field(2).expect("declared");
    let mut bytes = vec![0xff_u8; 256];
    bytes[64] = 0xf3;
    bytes[250..252].copy_from_slice(&0xbeef_u16.to_le_bytes());
    bytes[252..256].copy_from_slice(&[0xa5, 0x5a, 0x00, 0x81]);
    let epoch = Epoch {
        instance: INSTANCE,
        sequence: 0,
    };
    let mut image =
        StateImage::open(SharedLayout::clone(&layout), epoch, bytes).expect("canonical");
    purrdf_testkit::assert_golden!("layout_status_256.hex", &hex_dump(image.as_bytes()));
    assert_eq!(
        image.read(status, 257).expect("readable"),
        Some(Value::Enum(0))
    );

    let span = layout.span(status, 257).expect("in range");
    assert_eq!(span.byte_range(), 64..65);
    assert_eq!(span.mask(64), 0x0c);

    let before = image.as_bytes().to_vec();
    image
        .write(status, 257, Some(Value::Enum(1)))
        .expect("admitted code");
    let after = image.as_bytes();
    assert_eq!((before[64], after[64]), (0xf3, 0xf7));
    assert!(
        (0..256)
            .filter(|at| *at != 64)
            .all(|at| before[at] == after[at])
    );
    for neighbour in [256, 258, 259] {
        assert_eq!(
            image.read(status, neighbour).expect("readable"),
            Some(Value::Enum(3))
        );
    }
    assert_eq!(
        image.read(counter, 0).expect("readable"),
        Some(Value::Unsigned(0xbeef))
    );
    assert_eq!(after[252..256], [0xa5, 0x5a, 0x00, 0x81]);
}

/// One field of each admitted kind.
fn kinds() -> LayoutSpec {
    LayoutSpec {
        schema: SchemaSpec {
            fields: vec![
                FieldSpec::new(
                    1,
                    "level".to_owned(),
                    KindSpec::Enum {
                        bits: 3,
                        dictionary: 1,
                    },
                    None,
                ),
                FieldSpec::new(
                    2,
                    "label".to_owned(),
                    KindSpec::Reference { bits: 2, table: 1 },
                    None,
                ),
                FieldSpec::new(3, "total".to_owned(), KindSpec::Unsigned { bits: 64 }, None),
                FieldSpec::new(4, "tag".to_owned(), KindSpec::Bytes { length: 4 }, None),
                FieldSpec::new(5, "flag".to_owned(), KindSpec::Boolean, None),
                FieldSpec::new(
                    6,
                    "load".to_owned(),
                    KindSpec::Scaled {
                        bits: 12,
                        signed: true,
                        exponent: -1,
                        unit: "http://example.org/unit/percent".to_owned(),
                    },
                    None,
                ),
                FieldSpec::new(
                    7,
                    "counts".to_owned(),
                    KindSpec::Unsigned { bits: 10 },
                    Some(6),
                ),
                FieldSpec::new(
                    8,
                    "deltas".to_owned(),
                    KindSpec::Signed { bits: 7 },
                    Some(5),
                ),
                FieldSpec::new(
                    9,
                    "serial".to_owned(),
                    KindSpec::Unsigned { bits: 32 },
                    None,
                ),
            ],
            records: vec![],
            dictionaries: vec![DictionarySpec {
                id: 1,
                name: "level".to_owned(),
                entries: (0..5)
                    .map(|code| EntrySpec {
                        code,
                        name: format!("http://example.org/level/{code}"),
                    })
                    .collect(),
            }],
            tables: vec![TableSpec {
                id: 1,
                name: "labels".to_owned(),
                values: vec![b"alpha".to_vec(), b"beta".to_vec(), b"gamma".to_vec()],
            }],
        },
        physical: PhysicalSpec {
            size: 32,
            placements: vec![
                place(1, 0, 0),
                place(2, 3, 0),
                place(5, 5, 0),
                place(6, 6, 0),
                place(3, 24, 0),
                place(4, 88, 0),
                place(7, 120, 0),
                place(8, 180, 0),
                PlacementSpec {
                    field: 9,
                    bit_offset: 224,
                    stride_bits: 0,
                    big_endian: true,
                },
            ],
            reserved: vec![
                RegionSpec {
                    bit_offset: 18,
                    bits: 6,
                },
                RegionSpec {
                    bit_offset: 215,
                    bits: 9,
                },
            ],
        },
    }
}

/// The schema and layout identities of the every-kind fixture are stored
/// values: a release pins them and `Layout::compile_pinned` refuses a
/// declaration that no longer reproduces them. A change to a hash domain, to
/// the order or encoding of the digest input or to the digest itself breaks
/// every stored pin, and this literal is what catches it.
#[test]
fn the_every_kind_identities_are_stable_digests() {
    let layout = compile(kinds());
    let pins = layout.pins();
    assert_eq!(
        (pins.schema.to_string(), pins.layout.to_string()),
        (
            "5ec0a74928c81eb95fb6cb5564bcddbfac250fa7b62621e592fa679c524e2398".to_owned(),
            "309caad687567ebe18e3628c76014e5aa85997df4a4ff0a1909e660316e47891".to_owned(),
        )
    );
}

/// Typed scalar and bulk writes round-trip through every admitted kind, and
/// the upper end of the 64-bit unsigned domain is exact.
#[test]
fn typed_scalar_and_bulk_writes_round_trip() {
    let layout = compile(kinds());
    let mut image = StateImage::new(SharedLayout::clone(&layout), INSTANCE).expect("allocated");
    let get = |id| layout.field(id).expect("declared");
    let values = [
        (1, Value::Enum(4)),
        (2, Value::Reference(2)),
        (3, Value::Unsigned(u64::MAX)),
        (4, Value::Bytes(b"\x00\xffAB")),
        (5, Value::Boolean(true)),
        (6, Value::Scaled(-2048)),
        (9, Value::Unsigned(0x0102_0304)),
    ];
    for (id, value) in values {
        image.write(get(id), 0, Some(value)).expect("in domain");
    }
    image
        .write_unsigned(get(7), 0, &[0, 1, 2, 1021, 1022, 1023])
        .expect("in domain");
    image
        .write_signed(get(8), 1, &[-64, -1, 0, 63])
        .expect("in domain");
    for (id, value) in values {
        assert_eq!(image.read(get(id), 0).expect("readable"), Some(value));
    }
    let mut counts = [0_u64; 6];
    image
        .read_unsigned(get(7), 0, &mut counts)
        .expect("in range");
    assert_eq!(counts, [0, 1, 2, 1021, 1022, 1023]);
    let mut deltas = [9_i64; 5];
    image.read_signed(get(8), 0, &mut deltas).expect("in range");
    assert_eq!(deltas, [0, -64, -1, 0, 63]);
    assert_eq!(image.as_bytes()[3..11], [0xff; 8]);
    assert_eq!(image.as_bytes()[28..32], [1, 2, 3, 4]);
    purrdf_testkit::assert_golden!("layout_kinds_32.hex", &hex_dump(image.as_bytes()));
}

/// Dense lanes have the scalar byte order and sign extension even on a
/// partial run with a tail. A late overflow cannot commit an earlier lane.
#[test]
fn dense_columns_agree_with_individual_elements() {
    for bits in [8_u8, 16, 32, 64] {
        for big_endian in [false, true] {
            let gap = u64::from(bits) * 39;
            let layout = compile(LayoutSpec {
                schema: SchemaSpec {
                    fields: vec![
                        FieldSpec::new(1, "u".into(), KindSpec::Unsigned { bits }, Some(39)),
                        FieldSpec::new(2, "s".into(), KindSpec::Signed { bits }, Some(39)),
                    ],
                    records: vec![],
                    dictionaries: vec![],
                    tables: vec![],
                },
                physical: PhysicalSpec {
                    size: gap / 4,
                    placements: vec![
                        PlacementSpec {
                            big_endian,
                            ..place(1, 0, 0)
                        },
                        PlacementSpec {
                            big_endian,
                            ..place(2, gap, 0)
                        },
                    ],
                    reserved: vec![],
                },
            });
            let u = layout.field(1).unwrap();
            let s = layout.field(2).unwrap();
            let mut image = StateImage::new(layout, INSTANCE).unwrap();
            let max = u64::MAX >> (64 - bits);
            let min = i64::MIN >> (64 - bits);
            let unsigned = std::array::from_fn::<_, 37, _>(|i| max - i as u64);
            let signed = std::array::from_fn::<_, 37, _>(|i| min + i64::try_from(i).unwrap());
            image.write_unsigned(u, 1, &unsigned).unwrap();
            image.write_signed(s, 1, &signed).unwrap();
            if bits < 64 {
                assert!(matches!(
                    image.write_unsigned(u, 1, &[0, max + 1]),
                    Err(AccessError::Overflow { .. })
                ));
                assert!(matches!(
                    image.write_signed(s, 1, &[0, min - 1]),
                    Err(AccessError::Overflow { .. })
                ));
            }
            let mut u_out = [0; 37];
            let mut s_out = [0; 37];
            image.read_unsigned(u, 1, &mut u_out).unwrap();
            image.read_signed(s, 1, &mut s_out).unwrap();
            assert_eq!(u_out, unsigned);
            assert_eq!(s_out, signed);
            for (i, (a, b)) in (1..).zip(unsigned.into_iter().zip(signed)) {
                assert_eq!(image.read(u, i).unwrap(), Some(Value::Unsigned(a)));
                assert_eq!(image.read(s, i).unwrap(), Some(Value::Signed(b)));
            }
            assert_eq!(image.read(u, 0).unwrap(), Some(Value::Unsigned(0)));
            assert_eq!(image.read(s, 38).unwrap(), Some(Value::Signed(0)));
        }
    }
}

/// Every refused write leaves every byte of the image unchanged, and its
/// valid neighbour succeeds.
#[test]
fn refused_writes_preserve_every_byte() {
    let layout = compile(kinds());
    let other = compile(pairs_spec(32));
    let mut image = StateImage::new(SharedLayout::clone(&layout), INSTANCE).expect("allocated");
    let get = |id| layout.field(id).expect("declared");
    image.write_unsigned(get(7), 0, &[5; 6]).expect("in domain");
    let snapshot = image.as_bytes().to_vec();

    let refuse = |image: &mut StateImage,
                  outcome: Result<(), AccessError>,
                  check: fn(&AccessError) -> bool| {
        let error = outcome.expect_err("refused");
        assert!(check(&error), "unexpected refusal {error:?}");
        assert_eq!(image.as_bytes(), snapshot.as_slice());
    };
    let stale = other.field(2).expect("declared");
    let outcome = image.write(stale, 0, Some(Value::Unsigned(1)));
    refuse(&mut image, outcome, |error| {
        matches!(error, AccessError::StaleLayout { .. })
    });
    let outcome = image.write(get(1), 0, Some(Value::Enum(5)));
    refuse(&mut image, outcome, |error| {
        matches!(error, AccessError::InvalidEnum { code: 5, .. })
    });
    let outcome = image.write(get(2), 0, Some(Value::Reference(3)));
    refuse(&mut image, outcome, |error| {
        matches!(
            error,
            AccessError::BadReference {
                reference: 3,
                len: 3,
                ..
            }
        )
    });
    let outcome = image.write_unsigned(get(7), 0, &[1, 2, 1024]);
    refuse(&mut image, outcome, |error| {
        matches!(
            error,
            AccessError::Overflow {
                value: 1024,
                bits: 10,
                ..
            }
        )
    });
    let outcome = image.write_signed(get(8), 0, &[0, -65]);
    refuse(&mut image, outcome, |error| {
        matches!(
            error,
            AccessError::Overflow {
                value: -65,
                bits: 7,
                ..
            }
        )
    });
    let outcome = image.write(get(6), 0, Some(Value::Scaled(2048)));
    refuse(&mut image, outcome, |error| {
        matches!(error, AccessError::Overflow { value: 2048, .. })
    });
    let outcome = image.write(get(7), 6, Some(Value::Unsigned(1)));
    refuse(&mut image, outcome, |error| {
        matches!(
            error,
            AccessError::IndexOutOfRange {
                index: 6,
                count: 6,
                ..
            }
        )
    });
    let outcome = image.write_unsigned(get(7), 4, &[1, 1, 1]);
    refuse(&mut image, outcome, |error| {
        matches!(error, AccessError::IndexOutOfRange { .. })
    });
    let outcome = image.write(get(3), 0, Some(Value::Signed(1)));
    refuse(&mut image, outcome, |error| {
        matches!(error, AccessError::KindMismatch { .. })
    });
    let outcome = image.write(get(4), 0, Some(Value::Bytes(b"abc")));
    refuse(&mut image, outcome, |error| {
        matches!(error, AccessError::BytesLength { .. })
    });
    let outcome = image.write(get(5), 0, None);
    refuse(&mut image, outcome, |error| {
        matches!(error, AccessError::NotOptional { .. })
    });

    for (id, index, value) in [
        (1, 0, Value::Enum(4)),
        (2, 0, Value::Reference(2)),
        (7, 5, Value::Unsigned(1023)),
        (8, 4, Value::Signed(-64)),
        (6, 0, Value::Scaled(2047)),
    ] {
        image
            .write(get(id), index, Some(value))
            .expect("the neighbouring value is admitted");
    }
}

/// A patch is checked when staged and bound to its layout and epoch: after
/// the image moves to the next epoch, even under the same layout, the patch
/// is refused and the image is unchanged.
#[test]
fn patches_are_bound_to_their_epoch_and_layout() {
    let layout = compile(pairs_spec(32));
    let exposure = layout.field(2).expect("declared");
    let image = StateImage::new(SharedLayout::clone(&layout), INSTANCE).expect("allocated");
    let mut patch = image.patch().expect("retain layout");
    patch
        .set(exposure, 7, Some(Value::Unsigned(46)))
        .expect("in domain");
    assert!(matches!(
        patch.set(exposure, 32, Some(Value::Unsigned(1))),
        Err(AccessError::IndexOutOfRange { .. })
    ));
    let (mut next, report) = image.relayout(&layout).expect("same layout");
    assert_eq!(next.epoch().sequence, 1);
    assert_eq!(report.carried, [1, 2]);
    let before = next.as_bytes().to_vec();
    assert!(matches!(
        next.apply(&patch),
        Err(AccessError::StaleEpoch {
            expected: Epoch { sequence: 0, .. },
            actual: Epoch { sequence: 1, .. }
        })
    ));
    assert_eq!(next.as_bytes(), before.as_slice());
    let mut fresh = next.patch().expect("retain layout");
    fresh
        .set(exposure, 7, Some(Value::Unsigned(46)))
        .expect("in domain");
    next.apply(&fresh).expect("current epoch");
    assert_eq!(next.as_bytes()[30], 46);
}

/// Moving to a layout with a longer array carries every value, starts the
/// new elements absent and advances the epoch. A field that changes its
/// domain is refused.
#[test]
fn a_layout_change_creates_the_next_epoch() {
    let layout = compile(pairs_spec(32));
    let mut image = StateImage::new(SharedLayout::clone(&layout), INSTANCE).expect("allocated");
    let temperature = layout.field(1).expect("declared");
    image
        .write(temperature, 31, Some(Value::Signed(-7)))
        .expect("in domain");
    let wider = compile(pairs_spec(40));
    assert_eq!(wider.size(), 165);
    assert_ne!(wider.pins().schema, layout.pins().schema);
    let (next, report) = image.relayout(&wider).expect("compatible");
    assert_eq!(
        next.epoch(),
        Epoch {
            instance: INSTANCE,
            sequence: 1
        }
    );
    assert_eq!(
        (report.carried.as_slice(), report.dropped.len()),
        (&[1, 2][..], 0)
    );
    let moved = wider.field(1).expect("declared");
    assert_eq!(
        next.read(moved, 31).expect("readable"),
        Some(Value::Signed(-7))
    );
    assert_eq!(next.read(moved, 39).expect("readable"), None);
    assert!(matches!(
        image.read(moved, 0),
        Err(AccessError::StaleLayout { .. })
    ));

    let mut retyped = pairs_spec(32);
    retyped.schema.fields[0].kind = KindSpec::Unsigned { bits: 16 };
    let retyped = compile(retyped);
    assert!(matches!(
        image.relayout(&retyped),
        Err(AccessError::Incompatible { field: 1 })
    ));
}

/// A record reads and writes all its members, and a refused member leaves
/// the other member unwritten.
#[test]
fn records_write_all_members_or_none() {
    let layout = compile(pairs_spec(32));
    let record = layout.record(10).expect("declared");
    let mut image = StateImage::new(SharedLayout::clone(&layout), INSTANCE).expect("allocated");
    image
        .write_record(
            record,
            5,
            &[Some(Value::Signed(-5)), Some(Value::Unsigned(9))],
        )
        .expect("in domain");
    let before = image.as_bytes().to_vec();
    assert!(matches!(
        image.write_record(record, 6, &[Some(Value::Signed(1)), Some(Value::Signed(1))]),
        Err(AccessError::KindMismatch { field: 2, .. })
    ));
    assert_eq!(image.as_bytes(), before.as_slice());
    let mut out = [None; 2];
    image.read_record(record, 5, &mut out).expect("in range");
    assert_eq!(out, [Some(Value::Signed(-5)), Some(Value::Unsigned(9))]);
}

/// The pins are a function of the declaration, not of its spelling order,
/// and a release pin refuses a changed declaration.
#[test]
fn pins_identify_the_declaration() {
    let first = Layout::compile(pairs_spec(32)).expect("compiles");
    let mut reordered = pairs_spec(32);
    reordered.schema.fields.reverse();
    reordered.physical.placements.reverse();
    let second = Layout::compile(reordered).expect("compiles");
    assert_eq!(first.pins(), second.pins());
    let mut moved_spec = pairs_spec(32);
    moved_spec.physical.size += 1;
    moved_spec.physical.placements[2].bit_offset += 8;
    let moved_layout = Layout::compile(moved_spec.clone()).expect("compiles");
    assert_eq!(moved_layout.pins().schema, first.pins().schema);
    assert_ne!(moved_layout.pins().layout, first.pins().layout);
    assert!(matches!(
        Layout::compile_pinned(moved_spec, first.pins()),
        Err(LayoutError::PinMismatch {
            space: "layout",
            ..
        })
    ));
    Layout::compile_pinned(pairs_spec(32), first.pins()).expect("the pinned declaration");
}

/// Compilation validates the whole layout: each refusal is checked next to
/// the base declaration, which compiles.
#[test]
fn compilation_refuses_invalid_layouts() {
    Layout::compile(kinds()).expect("the neighbouring valid layout");
    type Mutation = fn(&mut LayoutSpec);
    type Check = fn(&LayoutError) -> bool;
    let cases: [(Mutation, Check); 16] = [
        (
            |spec| spec.physical.placements[3].bit_offset = 20,
            |error| {
                matches!(
                    error,
                    LayoutError::Overlap {
                        first: Occupant::Reserved(0),
                        ..
                    } | LayoutError::Overlap {
                        second: Occupant::Reserved(0),
                        ..
                    }
                )
            },
        ),
        (
            |spec| spec.physical.placements[6].stride_bits = 9,
            |error| {
                matches!(
                    error,
                    LayoutError::InvalidStride {
                        field: 7,
                        stride: 9,
                        width: 10
                    }
                )
            },
        ),
        (
            |spec| {
                spec.schema.fields[0].kind = KindSpec::Enum {
                    bits: 3,
                    dictionary: 9,
                }
            },
            |error| {
                matches!(
                    error,
                    LayoutError::Unknown {
                        space: "dictionary",
                        id: 9,
                        ..
                    }
                )
            },
        ),
        (
            |spec| spec.schema.fields[1].kind = KindSpec::Reference { bits: 2, table: 9 },
            |error| {
                matches!(
                    error,
                    LayoutError::Unknown {
                        space: "table",
                        id: 9,
                        ..
                    }
                )
            },
        ),
        (
            |spec| spec.schema.fields[1].id = 1,
            |error| {
                matches!(
                    error,
                    LayoutError::DuplicateId {
                        space: "field",
                        id: 1
                    }
                )
            },
        ),
        (
            |spec| spec.physical.placements[8].bit_offset = 232,
            |error| {
                matches!(
                    error,
                    LayoutError::OutOfBounds {
                        occupant: Occupant::Field(9),
                        end_bit: 264,
                        size_bits: 256
                    }
                )
            },
        ),
        (
            |spec| spec.physical.placements[6].bit_offset = u64::MAX - 8,
            |error| {
                matches!(
                    error,
                    LayoutError::Overflow {
                        occupant: Occupant::Field(7)
                    }
                )
            },
        ),
        (
            |spec| spec.physical.placements[8].bit_offset = 220,
            |error| matches!(error, LayoutError::Misaligned { field: 9, .. }),
        ),
        (
            |spec| spec.schema.fields[2].kind = KindSpec::Unsigned { bits: 65 },
            |error| matches!(error, LayoutError::InvalidWidth { field: 3, bits: 65 }),
        ),
        (
            |spec| {
                spec.schema.fields[0].kind = KindSpec::Enum {
                    bits: 2,
                    dictionary: 1,
                }
            },
            |error| matches!(error, LayoutError::Dictionary { dictionary: 1, .. }),
        ),
        (
            |spec| {
                spec.schema.dictionaries[0].entries.remove(0);
            },
            |error| matches!(error, LayoutError::Dictionary { dictionary: 1, .. }),
        ),
        (
            |spec| spec.schema.tables[0].values.clear(),
            |error| matches!(error, LayoutError::Table { table: 1, .. }),
        ),
        (
            |spec| spec.physical.reserved[1].bits = 0,
            |error| matches!(error, LayoutError::EmptyRegion { region: 1 }),
        ),
        (
            |spec| {
                spec.physical.reserved = vec![
                    RegionSpec {
                        bit_offset: 215,
                        bits: 9,
                    },
                    RegionSpec {
                        bit_offset: 17,
                        bits: 7,
                    },
                ];
            },
            |error| {
                matches!(
                    error,
                    LayoutError::Overlap {
                        first: Occupant::Field(6),
                        second: Occupant::Reserved(1),
                        bit: 17
                    }
                )
            },
        ),
        (
            |spec| spec.schema.fields[6].count = Some(0),
            |error| matches!(error, LayoutError::EmptyArray { field: 7 }),
        ),
        (
            |spec| {
                spec.physical.placements.pop();
            },
            |error| matches!(error, LayoutError::Unplaced { field: 9 }),
        ),
    ];
    for (mutate, check) in cases {
        let mut spec = kinds();
        mutate(&mut spec);
        let error = Layout::compile(spec).expect_err("an invalid layout");
        assert!(check(&error), "unexpected refusal {error:?}");
    }
}

/// A dense array is checked as one interval, so compiling a billion-element
/// Boolean array does not visit its elements, and a field in the next bit
/// still compiles beside it.
#[test]
fn a_dense_array_compiles_without_visiting_its_elements() {
    let count = 4_000_000_000_u64;
    let spec = LayoutSpec {
        schema: SchemaSpec {
            fields: vec![
                FieldSpec::new(1, "bits".to_owned(), KindSpec::Boolean, Some(count)),
                FieldSpec::new(2, "tail".to_owned(), KindSpec::Unsigned { bits: 8 }, None),
            ],
            records: vec![],
            dictionaries: vec![],
            tables: vec![],
        },
        physical: PhysicalSpec {
            size: count / 8 + 1,
            placements: vec![place(1, 0, 1), place(2, count, 0)],
            reserved: vec![],
        },
    };
    let layout = Layout::compile(spec).expect("a dense array and its neighbour");
    assert_eq!(layout.size() as u64, count / 8 + 1);
}

/// A relayout carries a scaled count only when its unit is unchanged: a changed
/// unit gives the same stored count a new meaning, so it is refused, and an
/// unchanged unit carries.
#[test]
fn a_relayout_that_changes_a_scaled_unit_is_refused() {
    let source = compile(kinds());
    let image = StateImage::new(SharedLayout::clone(&source), INSTANCE).expect("allocated");
    let (_, report) = image
        .relayout(&compile(kinds()))
        .expect("the same unit carries");
    assert!(report.carried.contains(&6));
    let mut spec = kinds();
    if let KindSpec::Scaled { unit, .. } = &mut spec.schema.fields[5].kind {
        *unit = "http://example.org/unit/ratio".to_owned();
    }
    let Err(error) = image.relayout(&compile(spec)) else {
        panic!("a changed unit is refused");
    };
    assert!(matches!(error, AccessError::Incompatible { field: 6 }));
}

/// Two progressions are compared by their element arithmetic. Interleaved
/// elements that touch but share no bit compile. A progression whose elements
/// meet another's only in a later pair is refused at the first shared bit,
/// with the occupant that starts earlier reported first.
#[test]
fn progressions_are_refused_at_their_first_shared_bit() {
    let spec =
        |second_offset: u64, second_stride: u64, second_bits: u8, second_count: u64| LayoutSpec {
            schema: SchemaSpec {
                fields: vec![
                    FieldSpec::new(
                        1,
                        "first".to_owned(),
                        KindSpec::Unsigned { bits: 8 },
                        Some(8),
                    ),
                    FieldSpec::new(
                        2,
                        "second".to_owned(),
                        KindSpec::Unsigned { bits: second_bits },
                        Some(second_count),
                    ),
                ],
                records: vec![],
                dictionaries: vec![],
                tables: vec![],
            },
            physical: PhysicalSpec {
                size: 32,
                placements: vec![
                    place(1, 0, 32),
                    PlacementSpec {
                        field: 2,
                        bit_offset: second_offset,
                        stride_bits: second_stride,
                        big_endian: false,
                    },
                ],
                reserved: vec![],
            },
        };
    // Elements [8 + 32k, 16 + 32k) touch [32k, 8 + 32k) and share no bit.
    Layout::compile(spec(8, 32, 8, 8)).expect("adjacent interleaved elements compile");
    // Elements of 4 bits at 12 + 40k meet [128, 136) at bit 132, the first
    // pair of elements that share a bit.
    let error = Layout::compile(spec(12, 40, 4, 4)).expect_err("bit 132 is shared");
    assert!(
        matches!(
            error,
            LayoutError::Overlap {
                first: Occupant::Field(1),
                second: Occupant::Field(2),
                bit: 132
            }
        ),
        "{error:?}"
    );
}

/// Two interleaved arrays of byte strings, each of `count` elements of
/// `LENGTH` bytes, with the second starting at `second_offset`.
fn interleaved_byte_arrays(
    count: u64,
    second_offset: u64,
    first_stride: u64,
    second_stride: u64,
) -> LayoutSpec {
    const LENGTH: u32 = 4 << 20;
    let last_end =
        (count - 1) * first_stride.max(second_stride) + second_offset + u64::from(LENGTH) * 8;
    LayoutSpec {
        schema: SchemaSpec {
            fields: vec![
                FieldSpec::new(
                    1,
                    "first".to_owned(),
                    KindSpec::Bytes { length: LENGTH },
                    Some(count),
                ),
                FieldSpec::new(
                    2,
                    "second".to_owned(),
                    KindSpec::Bytes { length: LENGTH },
                    Some(count),
                ),
            ],
            records: vec![],
            dictionaries: vec![],
            tables: vec![],
        },
        physical: PhysicalSpec {
            size: last_end.div_ceil(8),
            placements: vec![
                place(1, 0, first_stride),
                PlacementSpec {
                    field: 2,
                    bit_offset: second_offset,
                    stride_bits: second_stride,
                    big_endian: false,
                },
            ],
            reserved: vec![],
        },
    }
}

/// Deciding two interleaved arrays costs at most the stated number of
/// candidate offsets, or the element count of the shorter array. Arrays of
/// wide elements whose strides share only a byte need more candidates than the
/// limit, and are decided element by element when one array is short: a
/// disjoint pair compiles and a pair that shares a bit reports it.
#[test]
fn a_short_pair_with_many_candidates_is_decided_by_its_elements() {
    let width = (4_u64 << 20) * 8;
    // Strides of two widths share the factor of a width: one candidate.
    Layout::compile(interleaved_byte_arrays(2, width, 2 * width, 2 * width))
        .expect("aligned interleaving compiles");
    // Strides that share only a byte need 2^23 candidates, but the arrays hold
    // two elements each and are disjoint: [0, W), [W, 2W), [2W + 8, 3W + 8)
    // and [3W + 16, 4W + 16).
    Layout::compile(interleaved_byte_arrays(
        2,
        width,
        2 * width + 8,
        2 * width + 16,
    ))
    .expect("a disjoint pair of two elements is decided without the candidate walk");
    // The same strides with the second array starting at bit 8 share bit 8.
    let error = Layout::compile(interleaved_byte_arrays(2, 8, width + 8, width + 16))
        .expect_err("bit 8 is shared");
    assert!(
        matches!(
            error,
            LayoutError::Overlap {
                first: Occupant::Field(1),
                second: Occupant::Field(2),
                bit: 8
            }
        ),
        "{error:?}"
    );
}

/// A pair whose candidate count and whose shorter array both exceed the limit
/// is refused with the pair, the cheaper count and the limit, rather than
/// stalling the compiler.
#[test]
fn a_pair_that_is_expensive_on_every_route_is_refused() {
    let width = (4_u64 << 20) * 8;
    let count = (1 << 22) + 1;
    let error = Layout::compile(interleaved_byte_arrays(
        count,
        width,
        2 * width + 8,
        2 * width + 16,
    ))
    .expect_err("neither route is within its limit");
    assert!(
        matches!(
            error,
            LayoutError::OverlapCheckTooCostly {
                first: Occupant::Field(1),
                second: Occupant::Field(2),
                limit: 4_194_304,
                ..
            }
        ),
        "{error:?}"
    );
}

/// A byte string of `2^29 - 1` bytes has a width that fits in 32 bits and
/// compiles; one more byte does not, and is refused as an invalid width.
#[test]
fn a_byte_string_is_limited_to_the_bytes_whose_width_fits_32_bits() {
    let single = |length: u32| LayoutSpec {
        schema: SchemaSpec {
            fields: vec![FieldSpec::new(
                1,
                "blob".to_owned(),
                KindSpec::Bytes { length },
                None,
            )],
            records: vec![],
            dictionaries: vec![],
            tables: vec![],
        },
        physical: PhysicalSpec {
            size: u64::from(length),
            placements: vec![place(1, 0, 0)],
            reserved: vec![],
        },
    };
    Layout::compile(single((1 << 29) - 1)).expect("the longest byte string compiles");
    let error = Layout::compile(single(1 << 29)).expect_err("its width needs 33 bits");
    assert!(
        matches!(error, LayoutError::InvalidWidth { field: 1, .. }),
        "{error:?}"
    );
}

/// The JSON declaration records write the bytes a pinned declaration file
/// holds and read them back: declared member order, compact escapes, and an
/// undeclared member refused.
#[test]
fn declaration_records_keep_their_json_bytes() {
    use purrdf_lex::json::record::{FromJson, ToJson, from_slice, record_string};
    fn exact<T: FromJson + ToJson + PartialEq + std::fmt::Debug>(value: &T, expected: &str) {
        assert_eq!(record_string(value).unwrap(), expected);
        assert_eq!(&from_slice::<T>(expected.as_bytes()).unwrap(), value);
    }
    exact(
        &DictionarySpec {
            id: 7,
            name: "status \"code\"".to_owned(),
            entries: vec![
                EntrySpec {
                    code: 0,
                    name: "idle".to_owned(),
                },
                EntrySpec {
                    code: u64::MAX,
                    name: "é\u{1}".to_owned(),
                },
            ],
        },
        r#"{"id":7,"name":"status \"code\"","entries":[{"code":0,"name":"idle"},{"code":18446744073709551615,"name":"é\u0001"}]}"#,
    );
    exact(
        &RecordSpec {
            id: 3,
            name: "pair".to_owned(),
            members: vec![1, 2],
        },
        r#"{"id":3,"name":"pair","members":[1,2]}"#,
    );
    exact(
        &RegionSpec {
            bit_offset: 1024,
            bits: 32,
        },
        r#"{"bit_offset":1024,"bits":32}"#,
    );
    let undeclared = from_slice::<RegionSpec>(br#"{"bit_offset":0,"bits":1,"extra":0}"#);
    assert!(
        undeclared
            .unwrap_err()
            .message()
            .starts_with("unknown field `extra`")
    );
}
