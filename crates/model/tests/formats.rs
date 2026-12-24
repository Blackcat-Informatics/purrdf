// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Typed JSON, CBOR and YAML behavior at the model and wire boundaries.
use std::{borrow::Cow, error::Error as _};

use purrdf_lex::allocation::{Ceiling, Memory};
use purrdf_model::{
    Codec, Compound, Describe, DocumentAccount, DocumentStorage, Encode, EnumTag, Event,
    InputLimits, ModelErrorKind, ModelPath, OrderedMap, PathSegment, ReadHint, Scalar, Shape,
    ValueReader, ValueWriter, cbor::Cbor, decode, encode, json::Json,
};

#[global_allocator]
static GLOBAL: purrdf_alloc_probe::CountingAllocator = purrdf_alloc_probe::CountingAllocator;

fn read<'de, T: purrdf_model::Decode<'de>>(
    codec: &impl Codec,
    input: &'de [u8],
) -> Result<T, purrdf_model::ModelError> {
    decode(codec, input, InputLimits { max_bytes: 128 })
}

/// A recursive record can hit its nesting limit well before its byte ceiling.
#[test]
fn recursive_record_depth_is_checked_before_descending() {
    use purrdf_lex::allocation::{CapacitySpace, StorageError};
    use purrdf_model::json::record_string;
    struct Node {
        children: Vec<Self>,
    }
    purrdf_lex::json_record!(impl ToJson for Node { "children" => children });
    let mut root = Node {
        children: Vec::new(),
    };
    let limit = purrdf_lex::json::Limits::DEFAULT.max_depth;
    for _ in 1..limit / 2 {
        root = Node {
            children: vec![root],
        };
    }
    assert!(record_string(&root).is_ok());
    let too_deep = vec![root];
    let StorageError::Capacity(error) = record_string(&too_deep).unwrap_err() else {
        panic!("expected the record depth boundary");
    };
    assert_eq!(error.space, CapacitySpace::JsonRecordDepth);
    assert_eq!(error.limit(), limit as u128);
    assert_eq!(error.attempted(), limit as u128 + 1);
}

/// Declared JSON members keep the strict record's refusal priority, pointers,
/// and exact bytes even when nested free-form numbers exceed machine widths.
#[test]
fn indexed_record_matches_strict_json() {
    use purrdf_lex::json::{
        Value, WriteError,
        record::{FromJson, to_vec},
    };
    use purrdf_model::json::write_record;

    #[derive(Debug)]
    struct Row {
        count: u64,
        label: Option<String>,
        values: Vec<Value>,
    }
    purrdf_model::json_record!(Row as "row" {
        "count" => count: required, "a/b" => label: optional, "values" => values: defaulted,
    });
    let from = |source| Row::from_json(&purrdf_lex::json::read(source).unwrap());
    let row = from(r#"{"values":[[{"key":"𝄞\t","value":1.2300e+999}]],"a/b":null,"count":18446744073709551615}"#).unwrap();
    let expected = to_vec(&row);
    assert_eq!(
        write_record(&row, expected.len()).unwrap().as_bytes(),
        expected
    );
    assert!(
        matches!(write_record(&row, expected.len() - 1), Err(WriteError::Bytes { limit }) if limit == expected.len() as u64 - 1)
    );
    assert_eq!(from(r#"{"count":0}"#).unwrap().values, Vec::<Value>::new());
    let absent = from(r#"{"extra":1,"a/b":1,"a\/b":2}"#).unwrap_err();
    assert_eq!(absent.message(), "missing field `count`");
    let repeated = from(r#"{"extra":1,"a/b":1,"a\/b":2,"count":0}"#).unwrap_err();
    assert_eq!(repeated.pointer(), "/a~1b");
    assert_eq!(repeated.message(), "duplicate field `a/b`");
    let unknown = from(r#"{"extra":1,"count":0,"other":2}"#).unwrap_err();
    assert!(unknown.message().starts_with("unknown field `extra`"));
}

/// A derived field retains the complete integer and its conversion cause
/// through a sequence, without allocating during borrowed inspection.
#[test]
fn numeric_refusals_keep_operands_paths_and_native_causes() {
    use purrdf_model::error::ErrorValue;
    use purrdf_testkit::error_capture::Capture;
    #[derive(Debug, purrdf_model::Model)]
    struct Narrow {
        value: u8,
    }

    let json = Json::default();
    let error = read::<Vec<Narrow>>(
        &json,
        br#"[{"value":340282366920938463463374607431768211455}]"#,
    )
    .unwrap_err();
    let buffer = Vec::with_capacity(16);
    let window = purrdf_alloc_probe::CurrentThreadWindow::open();
    let capture = Capture::read_with_buffer(&error, buffer);
    assert_eq!(window.close().allocations, 0);
    assert_eq!(capture.code, Capture::read(error.kind()).code);
    let path = capture.records("path");
    assert!(matches!(path[0].field("index"), ErrorValue::Unsigned(0)));
    assert!(matches!(path[1].field("name"), ErrorValue::Text("value")));
    let range = capture.child("cause");
    assert!(matches!(
        range.field("value"),
        ErrorValue::Unsigned(u128::MAX)
    ));
    assert_eq!(range.child("cause").code, "integer-conversion-range");
    assert!(
        error
            .source()
            .unwrap()
            .source()
            .unwrap()
            .is::<std::num::TryFromIntError>()
    );
    let negative = read::<i8>(&json, b"-170141183460469231731687303715884105728").unwrap_err();
    assert!(matches!(
        Capture::read(&negative).child("cause").field("value"),
        ErrorValue::Signed(i128::MIN)
    ));
    let exponent = read::<f32>(&json, b"1e500").unwrap_err();
    let cause = Capture::read(&exponent).child("cause");
    assert!(matches!(cause.field("lexeme"), ErrorValue::Text("1e500")));
    assert!(matches!(cause.field("bits"), ErrorValue::Unsigned(32)));
    assert!(
        exponent
            .source()
            .unwrap()
            .source()
            .unwrap()
            .is::<purrdf_lex::json::Error>()
    );
    assert_eq!(
        read::<Vec<Narrow>>(&json, br#"[{"value":255}]"#).unwrap()[0].value,
        255
    );
}

#[test]
fn json_integer_lexemes_and_rust_ranges_stay_exact() {
    let json = Json::default();
    let mut out = Vec::new();
    encode(&json, &u128::MAX, &mut out).unwrap();
    assert_eq!(out, b"340282366920938463463374607431768211455");
    assert_eq!(read::<u128>(&json, &out).unwrap(), u128::MAX);
    assert!(read::<u128>(&json, b"340282366920938463463374607431768211456").is_err());
    assert_eq!(
        read::<i128>(&json, b"-170141183460469231731687303715884105728").unwrap(),
        i128::MIN
    );
    assert!(read::<i128>(&json, b"-170141183460469231731687303715884105729").is_err());
    assert_eq!(
        read::<i128>(&json, b"170141183460469231731687303715884105727").unwrap(),
        i128::MAX
    );
    assert!(read::<i128>(&json, b"170141183460469231731687303715884105728").is_err());
    assert_eq!(read::<u8>(&json, b"255").unwrap(), 255);
    assert!(read::<u8>(&json, b"256").is_err());
    assert_eq!(read::<u8>(&json, b"1").unwrap(), 1);
    assert!(read::<u8>(&json, b"1.0").is_err());
    assert!(read::<u8>(&json, b"1e0").is_err());
    assert_eq!(read::<u8>(&json, b"0").unwrap(), 0);
    assert!(read::<u8>(&json, b"-0").is_err());
}

/// Exact endpoints must survive the signed and unsigned event paths in both codecs.
#[test]
fn integer_endpoints_and_adjacent_overflow() {
    fn check<
        T: Copy + Encode + for<'de> purrdf_model::Decode<'de> + std::fmt::Debug + PartialEq,
    >(
        codec: &impl Codec,
        value: T,
    ) {
        let mut out = Vec::new();
        encode(codec, &value, &mut out).unwrap();
        assert_eq!(read::<T>(codec, &out).unwrap(), value);
    }
    macro_rules! widths {
        ($($ty:ty),+) => {$(
            for value in [<$ty>::MIN, <$ty>::MAX] {
                check(&Json::default(), value);
                check(&Cbor::default(), value);
            }
            let above = (i128::from(<$ty>::MAX) + 1).to_string();
            let below = (i128::from(<$ty>::MIN) - 1).to_string();
            for invalid in [above, below] {
                assert!(read::<$ty>(&Json::default(), invalid.as_bytes()).is_err());
            }
        )+};
    }
    widths!(i8, i16, i32, i64, u8, u16, u32, u64);
    check(&Json::default(), isize::MAX);
    check(&Cbor::default(), isize::MAX);
    let above = (isize::MAX as i128 + 1).to_string();
    assert!(read::<isize>(&Json::default(), above.as_bytes()).is_err());
}

/// Preserve signed zero, subnormals and the largest finite floats without widening.
#[test]
fn json_float_and_character_boundaries() {
    let json = Json::default();
    macro_rules! floats {
        ($ty:ty, $overflow:literal) => {
            for value in [-0.0, <$ty>::from_bits(1), <$ty>::MIN_POSITIVE, <$ty>::MAX] {
                let mut out = Vec::new();
                encode(&json, &value, &mut out).unwrap();
                assert_eq!(read::<$ty>(&json, &out).unwrap().to_bits(), value.to_bits());
            }
            assert!(read::<$ty>(&json, $overflow).is_err());
            assert!(encode(&json, &<$ty>::INFINITY, &mut Vec::new()).is_err());
        };
    }
    floats!(f32, b"3.5e38");
    floats!(f64, b"1.8e308");
    assert_eq!(read::<char>(&json, br#""\ud83d\udc08""#).unwrap(), '🐈');
    assert!(read::<char>(&json, br#""ab""#).is_err());
    assert!(read::<char>(&json, br#""""#).is_err());
    read::<()>(&json, b"null").unwrap();
    assert!(read::<()>(&json, b"false").is_err());
}

#[test]
fn json_borrowing_and_duplicate_field_offset() {
    let json = Json::default();
    let token = br#""clean""#;
    assert!(core::ptr::eq(
        read::<&str>(&json, token).unwrap().as_ptr(),
        token[1..].as_ptr()
    ));
    let escaped = br#""cl\u0065an""#;
    assert!(read::<&str>(&json, escaped).is_err());
    assert!(
        matches!(read::<Cow<'_, str>>(&json, escaped).unwrap(), Cow::Owned(value) if value == "clean")
    );

    let path = ModelPath::root();
    let mut reader = json.reader(br#"{"id":1,"\u0069d":2}"#).unwrap();
    let record = ReadHint::Value(Shape::Record(&[]));
    assert!(matches!(
        reader.read(&path, record).unwrap(),
        Some(Event::Begin {
            kind: Compound::Record,
            ..
        })
    ));
    assert_eq!(
        reader.read(&path, ReadHint::Field).unwrap(),
        Some(Event::Field(Cow::Borrowed("id")))
    );
    assert_eq!(
        reader
            .read(&path.field("id"), ReadHint::Value(u8::describe().shape))
            .unwrap(),
        Some(Event::Scalar(Scalar::Unsigned(1)))
    );
    let refusal = reader.read(&path, ReadHint::Field).unwrap_err();
    assert_eq!(
        refusal.path().unwrap(),
        &[PathSegment::Key("id".to_owned())]
    );
    let cause = refusal
        .source()
        .unwrap()
        .downcast_ref::<purrdf_lex::json::Error>()
        .unwrap();
    assert_eq!(cause.kind(), purrdf_lex::json::ErrorKind::DuplicateMember);
    assert_eq!(cause.offset(), 8);
}

#[test]
fn json_writer_refuses_duplicate_decoded_names_before_their_output() {
    use purrdf_lex::json::{Error, ErrorKind};
    use purrdf_model::{Encode, ModelError};

    struct Object {
        record: bool,
        second: &'static str,
    }

    impl Encode for Object {
        fn encode(
            &self,
            root: &ModelPath<'_>,
            out: &mut dyn ValueWriter,
        ) -> Result<(), ModelError> {
            out.write(
                root,
                Event::Begin {
                    kind: if self.record {
                        Compound::Record
                    } else {
                        Compound::Map
                    },
                    members: Some(2),
                },
            )?;
            for (index, name) in ["é\n", self.second].into_iter().enumerate() {
                let key = if index == 0 {
                    Cow::Borrowed(name)
                } else {
                    Cow::Owned(name.to_owned())
                };
                let (path, event) = if self.record {
                    (root.field(name), Event::Field(key))
                } else {
                    (root.index(index), Event::Scalar(Scalar::Text(key)))
                };
                out.write(&path, event)?;
                out.write(&path, Event::Scalar(Scalar::Bool(true)))?;
            }
            out.write(root, Event::End)
        }
    }

    let results = [true, false].map(|record| {
        let mut bytes = Vec::new();
        let valid = Object {
            record,
            second: "other",
        };
        encode(&Json::default(), &valid, &mut bytes).unwrap();
        assert_eq!(bytes, r#"{"é\n":true,"other":true}"#.as_bytes());

        bytes.clear();
        let duplicate = Object {
            record,
            second: "é\n",
        };
        let result = encode(&Json::default(), &duplicate, &mut bytes);
        (record, result, bytes)
    });
    assert!(
        results.iter().all(|(_, result, _)| result.is_err()),
        "{results:?}"
    );
    for (record, result, bytes) in results {
        let error = result.unwrap_err();
        let prefix = r#"{"é\n":true"#.as_bytes();
        assert_eq!(bytes, prefix);
        let native = error.source().unwrap().downcast_ref::<Error>().unwrap();
        assert_eq!(native.kind(), ErrorKind::DuplicateMember);
        assert_eq!(native.offset(), prefix.len() + 1);
        let segment = if record {
            PathSegment::Field("é\n")
        } else {
            PathSegment::Index(1)
        };
        assert_eq!(error.path().unwrap(), &[segment]);
    }
}

#[test]
fn cbor_wide_integers_use_bignums_only_beyond_the_native_heads() {
    let cbor = Cbor::default();
    let mut bytes = Vec::new();
    encode(&cbor, &u64::MAX, &mut bytes).unwrap();
    assert_eq!(bytes, [0x1b, 255, 255, 255, 255, 255, 255, 255, 255]);

    bytes.clear();
    encode(&cbor, &(u128::from(u64::MAX) + 1), &mut bytes).unwrap();
    assert_eq!(bytes, [0xc2, 0x49, 1, 0, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(
        read::<u128>(&cbor, &bytes).unwrap(),
        u128::from(u64::MAX) + 1
    );
    assert!(read::<u64>(&cbor, &bytes).is_err());

    bytes.clear();
    encode(&cbor, &u128::MAX, &mut bytes).unwrap();
    assert_eq!(bytes[..2], [0xc2, 0x50]);
    assert_eq!(bytes[2..], [255; 16]);
    assert_eq!(read::<u128>(&cbor, &bytes).unwrap(), u128::MAX);
    bytes[1] += 1;
    bytes.insert(2, 1);
    assert!(read::<u128>(&cbor, &bytes).is_err());

    bytes.clear();
    encode(&cbor, &i128::MIN, &mut bytes).unwrap();
    assert_eq!(bytes[..3], [0xc3, 0x50, 0x7f]);
    assert_eq!(read::<i128>(&cbor, &bytes).unwrap(), i128::MIN);
    bytes[2] = 0x80;
    assert!(read::<i128>(&cbor, &bytes).is_err());

    assert_eq!(read::<u8>(&cbor, &[0xc2, 0x41, 1]).unwrap(), 1);
    assert!(read::<u8>(&cbor, &[0xc2, 1]).is_err());
    assert!(read::<u8>(&cbor, &[0xc4, 1]).is_err());
}

#[test]
fn cbor_distinguishes_borrowed_text_and_bytes_and_preserves_nested_option() {
    let cbor = Cbor::default();
    let text = [0x61, b'x'];
    let bytes = [0x41, b'x'];
    assert!(core::ptr::eq(
        read::<&str>(&cbor, &text).unwrap().as_ptr(),
        text[1..].as_ptr()
    ));
    assert!(core::ptr::eq(
        read::<&[u8]>(&cbor, &bytes).unwrap().as_ptr(),
        bytes[1..].as_ptr()
    ));
    assert!(read::<&str>(&cbor, &bytes).is_err());
    assert!(read::<&[u8]>(&cbor, &text).is_err());
    assert!(
        matches!(read::<Cow<'_, str>>(&cbor, &[0x7f, 0x61, b'x', 0x61, b'y', 0xff]).unwrap(), Cow::Owned(value) if value == "xy")
    );
    assert!(matches!(
        read::<Cow<'_, [u8]>>(&cbor, &[0x5f, 0x41, 0xff, 0x41, 0x00, 0xff]).unwrap(),
        Cow::Owned(value) if value == [0xff, 0x00]
    ));
    let binary = purrdf_model::Bytes(vec![0xff, 0]);
    assert_eq!(
        read::<purrdf_model::Bytes>(&cbor, &[0x5f, 0x41, 0xff, 0x41, 0x00, 0xff]).unwrap(),
        binary
    );
    let mut encoded = Vec::new();
    encode(&cbor, &binary, &mut encoded).unwrap();
    assert_eq!(encoded, [0x42, 0xff, 0]);
    assert!(read::<Vec<u8>>(&cbor, &encoded).is_err());
    // Text chunks must each be UTF-8, even when their concatenation is valid.
    assert!(read::<Cow<'_, str>>(&cbor, &[0x7f, 0x61, 0xc3, 0x61, 0xa9, 0xff]).is_err());
    assert_eq!(
        read::<Cow<'_, str>>(&cbor, &[0x7f, 0x62, 0xc3, 0xa9, 0xff]).unwrap(),
        "é"
    );
    let mut out = Vec::new();
    encode(&cbor, &Some(None::<()>), &mut out).unwrap();
    assert_eq!(out, [0x81, 0x80]);
    assert_eq!(read::<Option<Option<()>>>(&cbor, &out).unwrap(), Some(None));
    assert!(encode(&Json::default(), &Some(None::<()>), &mut Vec::new()).is_err());
}

#[test]
fn cbor_typed_float_preserves_bits_outside_ordinary_validator_contract() {
    use purrdf_lex::cbor::{DecodeErrorKind, Limits, validate_deterministic};
    use purrdf_model::{Model, ModelErrorKind, check_encoding};

    #[derive(Model)]
    struct Reading {
        value: f32,
    }

    let codec = Cbor::default();
    let nan = f32::from_bits(0xff81_0012);
    let json = Json::default();
    let refused = check_encoding(&json, &Reading { value: nan }).unwrap_err();
    assert_eq!(refused.path().unwrap(), &[PathSegment::Field("value")]);
    assert!(matches!(refused.kind(), ModelErrorKind::Mismatch { .. }));
    assert!(matches!(
        purrdf_testkit::error_capture::Capture::read(&refused)
            .child("detail")
            .field("value"),
        purrdf_model::error::ErrorValue::Float32Bits(0xff81_0012)
    ));
    check_encoding(&codec, &Reading { value: nan }).unwrap();

    let mut bytes = Vec::new();
    encode(&codec, &nan, &mut bytes).unwrap();
    assert_eq!(bytes, [0xfa, 0xff, 0x81, 0, 0x12]);
    assert_eq!(
        read::<f32>(&codec, &bytes).unwrap().to_bits(),
        nan.to_bits()
    );
    assert!(matches!(
        validate_deterministic(&bytes, Limits::DEFAULT)
            .unwrap_err()
            .kind(),
        DecodeErrorKind::NotDeterministic(_)
    ));

    bytes.clear();
    let finite = 1.25_f32;
    check_encoding(&json, &Reading { value: finite }).unwrap();
    encode(&codec, &finite, &mut bytes).unwrap();
    validate_deterministic(&bytes, Limits::DEFAULT).unwrap();
    assert_eq!(
        read::<f32>(&codec, &bytes).unwrap().to_bits(),
        finite.to_bits()
    );
}

#[test]
fn cbor_map_order_uses_encoded_keys_and_never_stringifies_a_typed_key() {
    let cbor = Cbor::default();
    let root = ModelPath::root();
    let mut out = Vec::new();
    let mut writer = cbor.writer(&mut out).unwrap();
    writer
        .write(
            &root,
            Event::Begin {
                kind: Compound::Map,
                members: Some(2),
            },
        )
        .unwrap();
    writer
        .write(
            &root.index(0),
            Event::Scalar(Scalar::Text(Cow::Borrowed("1"))),
        )
        .unwrap();
    writer
        .write(&root.index(0), Event::Scalar(Scalar::Bool(false)))
        .unwrap();
    writer
        .write(&root.index(1), Event::Scalar(Scalar::Unsigned(1)))
        .unwrap();
    writer
        .write(&root.index(1), Event::Scalar(Scalar::Bool(true)))
        .unwrap();
    writer.write(&root, Event::End).unwrap();
    writer.finish(&root).unwrap();
    assert_eq!(out, [0xa2, 1, 0xf5, 0x61, b'1', 0xf4]);

    let mut reader = cbor.reader(&out).unwrap();
    let hint = ReadHint::Value(Shape::Map {
        key: u8::describe,
        value: bool::describe,
    });
    assert!(matches!(
        reader.read(&root, hint).unwrap(),
        Some(Event::Begin {
            kind: Compound::Map,
            ..
        })
    ));
    assert_eq!(
        reader.read(&root, ReadHint::Any).unwrap(),
        Some(Event::Scalar(Scalar::Unsigned(1)))
    );
    assert_eq!(
        reader.read(&root, ReadHint::Any).unwrap(),
        Some(Event::Scalar(Scalar::Bool(true)))
    );
    assert_eq!(
        reader.read(&root, ReadHint::Any).unwrap(),
        Some(Event::Scalar(Scalar::Text(Cow::Borrowed("1"))))
    );
    assert_eq!(
        reader.read(&root, ReadHint::Any).unwrap(),
        Some(Event::Scalar(Scalar::Bool(false)))
    );
    assert_eq!(reader.read(&root, ReadHint::End).unwrap(), Some(Event::End));
}

#[test]
fn cbor_orders_compound_keys_by_their_complete_wire_bytes() {
    let codec = Cbor::default();
    let p = ModelPath::root();
    let mut bytes = Vec::new();
    let mut writer = codec.writer(&mut bytes).unwrap();
    let compound = |kind, members| Event::Begin {
        kind,
        members: Some(members),
    };
    writer.write(&p, compound(Compound::Map, 2)).unwrap();
    for (number, text, value) in [(1, "z", true), (0, "aa", false)] {
        writer.write(&p, compound(Compound::Sequence, 2)).unwrap();
        writer
            .write(&p, Event::Scalar(Scalar::Unsigned(number)))
            .unwrap();
        writer
            .write(&p, Event::Scalar(Scalar::Text(Cow::Borrowed(text))))
            .unwrap();
        writer.write(&p, Event::End).unwrap();
        writer
            .write(&p, Event::Scalar(Scalar::Bool(value)))
            .unwrap();
    }
    writer.write(&p, Event::End).unwrap();
    writer.finish(&p).unwrap();
    // Bytewise order puts the longer encoded key first because its integer
    // component sorts earlier. A length-first sort reverses these entries.
    assert_eq!(
        bytes,
        [
            0xa2, 0x82, 0, 0x62, b'a', b'a', 0xf4, 0x82, 1, 0x61, b'z', 0xf5
        ]
    );

    let mut reader = codec.reader(&bytes).unwrap();
    let hint = ReadHint::Value(Shape::Map {
        key: u8::describe,
        value: bool::describe,
    });
    assert!(matches!(
        reader.read(&p, hint).unwrap(),
        Some(Event::Begin {
            kind: Compound::Map,
            ..
        })
    ));
    for (number, text, value) in [(0, "aa", false), (1, "z", true)] {
        assert!(matches!(
            reader.read(&p, ReadHint::Any).unwrap(),
            Some(Event::Begin {
                kind: Compound::Sequence,
                ..
            })
        ));
        assert_eq!(
            reader.read(&p, ReadHint::Any).unwrap(),
            Some(Event::Scalar(Scalar::Unsigned(number)))
        );
        assert_eq!(
            reader.read(&p, ReadHint::Any).unwrap(),
            Some(Event::Scalar(Scalar::Text(Cow::Borrowed(text))))
        );
        assert_eq!(reader.read(&p, ReadHint::Any).unwrap(), Some(Event::End));
        assert_eq!(
            reader.read(&p, ReadHint::Any).unwrap(),
            Some(Event::Scalar(Scalar::Bool(value)))
        );
    }
    assert_eq!(reader.read(&p, ReadHint::Any).unwrap(), Some(Event::End));
}

#[test]
fn json_text_key_wrappers_end_before_the_sibling_value() {
    let codec = Json::default();
    let p = ModelPath::root();
    let mut bytes = Vec::new();
    let mut writer = codec.writer(&mut bytes).unwrap();
    writer
        .write(
            &p,
            Event::Begin {
                kind: Compound::Map,
                members: Some(1),
            },
        )
        .unwrap();
    let wrap = || Event::Begin {
        kind: Compound::Newtype,
        members: Some(1),
    };
    writer.write(&p, wrap()).unwrap();
    writer.write(&p, wrap()).unwrap();
    writer
        .write(&p, Event::Scalar(Scalar::Text(Cow::Borrowed("id"))))
        .unwrap();
    writer.write(&p, Event::End).unwrap();
    writer.write(&p, Event::End).unwrap();
    writer.write(&p, Event::Scalar(Scalar::Bool(true))).unwrap();
    writer.write(&p, Event::End).unwrap();
    writer.finish(&p).unwrap();
    assert_eq!(bytes, br#"{"id":true}"#);

    let mut reader = codec.reader(&bytes).unwrap();
    let map = ReadHint::Value(Shape::Map {
        key: String::describe,
        value: bool::describe,
    });
    let key = ReadHint::Value(Shape::Newtype(String::describe));
    assert!(matches!(
        reader.read(&p, map).unwrap(),
        Some(Event::Begin {
            kind: Compound::Map,
            ..
        })
    ));
    assert_eq!(reader.read(&p, key).unwrap(), Some(wrap()));
    assert_eq!(reader.read(&p, key).unwrap(), Some(wrap()));
    assert_eq!(
        reader.read(&p, ReadHint::Value(Shape::Text)).unwrap(),
        Some(Event::Scalar(Scalar::Text(Cow::Borrowed("id"))))
    );
    assert_eq!(reader.read(&p, ReadHint::Any).unwrap(), Some(Event::End));
    assert_eq!(reader.read(&p, ReadHint::Any).unwrap(), Some(Event::End));
    assert_eq!(
        reader.read(&p, ReadHint::Any).unwrap(),
        Some(Event::Scalar(Scalar::Bool(true)))
    );
    assert_eq!(reader.read(&p, ReadHint::Any).unwrap(), Some(Event::End));
}

#[test]
fn json_sink_refusal_cannot_be_reported_as_complete_output() {
    struct CloseRefusal {
        refuse: bool,
        accepted: Vec<u8>,
    }
    impl purrdf_model::Sink for CloseRefusal {
        fn write_some(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if self.refuse && bytes == b"]" {
                return Err(std::io::ErrorKind::BrokenPipe.into());
            }
            self.accepted.extend_from_slice(bytes);
            Ok(bytes.len())
        }
    }
    let codec = Json::default();
    let p = ModelPath::root();
    for refuse in [false, true] {
        let mut sink = CloseRefusal {
            refuse,
            accepted: Vec::new(),
        };
        {
            let mut writer = codec.writer(&mut sink).unwrap();
            writer
                .write(
                    &p,
                    Event::Begin {
                        kind: Compound::Sequence,
                        members: Some(0),
                    },
                )
                .unwrap();
            let closed = writer.write(&p, Event::End);
            if refuse {
                let error = closed.unwrap_err();
                assert_eq!(
                    error
                        .source()
                        .unwrap()
                        .downcast_ref::<std::io::Error>()
                        .unwrap()
                        .kind(),
                    std::io::ErrorKind::BrokenPipe,
                );
                assert!(writer.finish(&p).is_err());
            } else {
                closed.unwrap();
                writer.finish(&p).unwrap();
            }
        }
        assert_eq!(sink.accepted, if refuse { &b"["[..] } else { &b"[]"[..] });
    }
}

#[derive(purrdf_model::Model, Debug, PartialEq, Eq)]
enum Mode {
    Off,
    #[model(alias = "Constant")]
    Fixed(u32),
    Range(i8, i8),
    Named {
        label: String,
        weight: Option<u16>,
    },
}

#[derive(purrdf_model::Model, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Level {
    Low,
    High,
}

#[derive(purrdf_model::Model, Debug, PartialEq)]
struct Settings {
    mode: Mode,
    levels: OrderedMap<Level, u8>,
    by_name: OrderedMap<String, Mode>,
    pair: (bool, Box<Mode>),
    window: [usize; 2],
    offset: isize,
}

fn settings() -> Settings {
    Settings {
        mode: Mode::Named {
            label: "main".to_owned(),
            weight: Some(3),
        },
        levels: OrderedMap::from_entries(&ModelPath::root(), [(Level::High, 2), (Level::Low, 1)])
            .unwrap(),
        by_name: OrderedMap::from_entries(
            &ModelPath::root(),
            [
                ("a".to_owned(), Mode::Off),
                ("b".to_owned(), Mode::Fixed(7)),
                ("c".to_owned(), Mode::Range(-1, 2)),
            ],
        )
        .unwrap(),
        pair: (true, Box::new(Mode::Off)),
        window: [0, usize::MAX],
        offset: isize::MIN,
    }
}

/// Every variant shape, maps, tuples, boxes, fixed arrays and pointer-sized
/// integers survive JSON, CBOR and YAML, and the JSON bytes state the external
/// enum representation and the key order of an ordered map built out of order.
#[test]
fn derived_enums_and_maps_round_trip_through_json_cbor_and_yaml() {
    let value = settings();
    let json = Json::default();
    let mut out = Vec::new();
    encode(&json, &value, &mut out).unwrap();
    let expected = format!(
        concat!(
            r#"{{"mode":{{"Named":{{"label":"main","weight":3}}}},"levels":{{"Low":1,"High":2}},"#,
            r#""by_name":{{"a":"Off","b":{{"Fixed":7}},"c":{{"Range":[-1,2]}}}},"#,
            r#""pair":[true,"Off"],"#,
            r#""window":[0,{}],"offset":{}}}"#
        ),
        usize::MAX,
        isize::MIN
    );
    assert_eq!(std::str::from_utf8(&out).unwrap(), expected);
    let limits = InputLimits { max_bytes: 4096 };
    assert_eq!(decode::<Settings>(&json, &out, limits).unwrap(), value);

    let cbor = Cbor::default();
    let mut out = Vec::new();
    encode(&cbor, &value, &mut out).unwrap();
    assert_eq!(decode::<Settings>(&cbor, &out, limits).unwrap(), value);

    let yaml = purrdf_model::yaml::Yaml::default();
    let mut out = Vec::new();
    yaml.encode(&value, &mut out).unwrap();
    let text = std::str::from_utf8(&out).unwrap();
    assert!(text.contains(r#"? "b" : {? "Fixed" : 7}, ? "c" : {? "Range" : [-1, 2]}"#));
    assert_eq!(yaml.decode::<Settings>(text).unwrap(), value);
}

/// Each refusal of the external representation, map keys, arity, length and
/// pointer width, beside the neighbouring input that must still decode.
#[test]
fn enum_map_and_width_refusals_keep_their_valid_neighbours() {
    let json = Json::default();
    let cbor = Cbor::default();
    let refused = |input: &[u8]| read::<Mode>(&json, input).unwrap_err();
    for (bad, good, expected) in [
        (&br#""Of""#[..], &br#""Off""#[..], Mode::Off),
        (br#"{"Off":null}"#, br#""Off""#, Mode::Off),
        (br#""Fixed""#, br#"{"Fixed":4}"#, Mode::Fixed(4)),
        (
            br#"{"Fixed":4,"Off":null}"#,
            br#"{"Constant":4}"#,
            Mode::Fixed(4),
        ),
        (
            br#"{"Range":[1]}"#,
            br#"{"Range":[1,-2]}"#,
            Mode::Range(1, -2),
        ),
    ] {
        assert!(matches!(
            refused(bad).kind(),
            ModelErrorKind::Mismatch { .. }
        ));
        assert_eq!(read::<Mode>(&json, good).unwrap(), expected);
    }
    // Wire shapes the external adapter refuses itself, each with the expected
    // refusal and a valid neighbour. JSON reports no member count, so the
    // member-count row uses YAML, which does, and the trailing-member row
    // uses CBOR, which reports none.
    let yaml = purrdf_model::yaml::Yaml::default();
    let expect = |error: &purrdf_model::ModelError, expected: &str| {
        assert!(
            matches!(error.kind(), ModelErrorKind::Mismatch { expected: found } if *found == expected),
            "{error:?}"
        );
    };
    expect(&refused(b"5"), "variant name or one-member variant map");
    expect(&refused(br#"{"Range":5}"#), "tuple variant payload");
    expect(&refused(br#"{"Named":5}"#), "record variant payload");
    assert_eq!(
        read::<Mode>(&json, br#"{"Named":{"label":"x","weight":null}}"#).unwrap(),
        Mode::Named {
            label: "x".to_owned(),
            weight: None
        }
    );
    expect(
        &read::<Mode>(&cbor, &[0xa1, 0x01, 0x04]).unwrap_err(),
        "CBOR text field name",
    );
    assert_eq!(
        read::<Mode>(&cbor, &[0xa1, 0x65, b'F', b'i', b'x', b'e', b'd', 0x04]).unwrap(),
        Mode::Fixed(4)
    );
    expect(
        match yaml
            .decode::<Mode>(r#"{"Fixed": 4, "Off": null}"#)
            .unwrap_err()
            .kind()
        {
            purrdf_model::yaml::ErrorKind::Model(error) => error,
            other => panic!("expected a model error, found {other:?}"),
        },
        "one-member variant map",
    );
    assert_eq!(
        yaml.decode::<Mode>(r#"{"Fixed": 4}"#).unwrap(),
        Mode::Fixed(4)
    );
    // {"Range": [1, 2], "Off": null}: the CBOR reader reports no count, so the
    // second member surfaces where the variant map must end.
    let extra = [
        0xa2, 0x65, b'R', b'a', b'n', b'g', b'e', 0x82, 0x01, 0x02, 0x63, b'O', b'f', b'f', 0xf6,
    ];
    expect(
        &read::<Mode>(&cbor, &extra).unwrap_err(),
        "end of one-member variant map",
    );
    let mut single = extra[..10].to_vec();
    single[0] = 0xa1;
    assert_eq!(read::<Mode>(&cbor, &single).unwrap(), Mode::Range(1, 2));
    let error = refused(br#""Of""#);
    assert_eq!(error.path().unwrap(), [PathSegment::Key("Of".to_owned())]);

    let tagged = {
        #[derive(purrdf_model::Model)]
        #[model(tag = "kind")]
        enum Tagged {
            Unit,
        }
        purrdf_model::check_encoding(&json, &Tagged::Unit).unwrap_err()
    };
    assert!(matches!(
        tagged.kind(),
        ModelErrorKind::Mismatch {
            expected: "external enum representation"
        }
    ));

    assert!(read::<[u8; 2]>(&json, b"[1,2,3]").is_err());
    assert_eq!(read::<[u8; 2]>(&json, b"[1,2]").unwrap(), [1, 2]);
    assert!(read::<(u8, u8)>(&json, b"[1,2,3]").is_err());
    assert!(read::<(u8, u8)>(&json, b"[1]").is_err());
    assert_eq!(read::<(u8, u8)>(&json, b"[1,2]").unwrap(), (1, 2));

    let above = (usize::MAX as u128 + 1).to_string();
    let error = read::<usize>(&json, above.as_bytes()).unwrap_err();
    assert!(matches!(
        error.kind(),
        ModelErrorKind::Malformed {
            expected: "usize",
            ..
        }
    ));
    assert!(read::<usize>(&json, b"-1").is_err());
    let max = usize::MAX.to_string();
    assert_eq!(read::<usize>(&json, max.as_bytes()).unwrap(), usize::MAX);
    let below = (isize::MIN as i128 - 1).to_string();
    let error = read::<isize>(&json, below.as_bytes()).unwrap_err();
    assert!(matches!(
        error.kind(),
        ModelErrorKind::Malformed {
            expected: "isize",
            ..
        }
    ));
    let min = isize::MIN.to_string();
    assert_eq!(read::<isize>(&json, min.as_bytes()).unwrap(), isize::MIN);

    // A CBOR map with a repeated text key: {"a": 1, "a": 2}, then distinct keys.
    let repeated = [0xa2, 0x61, b'a', 0x01, 0x61, b'a', 0x02];
    let distinct = [0xa2, 0x61, b'a', 0x01, 0x61, b'b', 0x02];
    let once = |error: purrdf_model::ModelError| {
        assert!(matches!(
            error.kind(),
            ModelErrorKind::Mismatch {
                expected: "map key supplied once"
            }
        ));
        assert_eq!(error.path().unwrap(), [PathSegment::Index(1)]);
    };
    once(read::<OrderedMap<String, u8>>(&cbor, &repeated).unwrap_err());
    assert_eq!(
        read::<OrderedMap<String, u8>>(&cbor, &distinct).unwrap(),
        OrderedMap::from_entries(
            &ModelPath::root(),
            [("a".to_owned(), 1), ("b".to_owned(), 2)]
        )
        .unwrap()
    );
}

type Account = DocumentAccount<Ceiling>;

/// A document account under a fixed ceiling, already holding `live` bytes of
/// the wrapped codec's own storage.
fn holding(live: usize, ceiling: usize) -> Account {
    let mut account = DocumentAccount::new(Ceiling(ceiling));
    account
        .document_memory(|memory| memory.add_bytes(live))
        .unwrap();
    account
}

/// Replays prepared events, so the public enum adapter can be driven with
/// wire shapes the shipped codecs never produce.
struct Script(std::collections::VecDeque<Event<'static>>, Account);

impl DocumentStorage for Script {
    type Admission = Ceiling;

    fn document_memory<T, E>(
        &mut self,
        body: impl FnOnce(&mut Memory<'_, Ceiling>) -> Result<T, E>,
    ) -> Result<T, E> {
        self.1.document_memory(body)
    }
}

impl<'de> ValueReader<'de> for Script {
    fn read(
        &mut self,
        _: &ModelPath<'_>,
        _: ReadHint,
    ) -> Result<Option<Event<'de>>, purrdf_model::ModelError> {
        Ok(self.0.pop_front())
    }
}

/// Distinguish an exact short count from an extra member and a missing terminator.
#[test]
fn decoded_member_count_preserves_the_observed_boundary() {
    use purrdf_hash::error::ErrorValue;
    use purrdf_testkit::error_capture::Capture;
    let read = |declared, end| {
        let mut events = std::collections::VecDeque::from([
            Event::Begin {
                kind: Compound::Sequence,
                members: Some(declared),
            },
            Event::Scalar(Scalar::Bool(true)),
        ]);
        if end {
            events.push_back(Event::End);
        }
        <Vec<bool> as purrdf_model::Decode>::decode(
            &ModelPath::root(),
            &mut Script(events, holding(0, usize::MAX)),
        )
    };
    assert_eq!(read(1, true).unwrap(), [true]);
    assert!(read(1, false).is_err());
    for (declared, field) in [(0, "minimum"), (2, "actual")] {
        let error = read(declared, true).unwrap_err();
        let detail = Capture::read(&error).child("detail");
        assert!(matches!(detail.field("declared"),ErrorValue::Unsigned(n) if n==declared as u128));
        assert!(matches!(detail.field(field), ErrorValue::Unsigned(1)));
    }
}

fn through_adapter(
    members: Option<usize>,
    key: Scalar<'static>,
) -> Result<Mode, purrdf_model::ModelError> {
    through_adapter_within(members, key, holding(0, usize::MAX)).0
}

fn through_adapter_within(
    members: Option<usize>,
    key: Scalar<'static>,
    account: Account,
) -> (Result<Mode, purrdf_model::ModelError>, usize) {
    let mut reader = purrdf_model::ExternalEnumReader::new(Script(
        [
            Event::Begin {
                kind: Compound::Map,
                members,
            },
            Event::Scalar(key),
            Event::Scalar(Scalar::Unsigned(4)),
            Event::End,
        ]
        .into(),
        account,
    ));
    let decoded = <Mode as purrdf_model::Decode>::decode(&ModelPath::root(), &mut reader);
    (decoded, reader.get_ref().1.live())
}

/// A variant key that is not text and a variant map with a declared count
/// other than one are refused by the public adapter itself, each beside the
/// neighbouring map that decodes.
#[test]
fn the_public_enum_adapter_refuses_a_non_text_key_and_a_wrong_member_count() {
    let mismatch = |result: Result<Mode, purrdf_model::ModelError>, expected: &str| {
        let error = result.unwrap_err();
        assert!(
            matches!(error.kind(), ModelErrorKind::Mismatch { expected: found } if *found == expected),
            "{error:?}"
        );
    };
    let text = || Scalar::Text(Cow::Borrowed("Fixed"));
    mismatch(through_adapter(Some(1), Scalar::Signed(1)), "variant name");
    assert_eq!(through_adapter(Some(1), text()).unwrap(), Mode::Fixed(4));
    mismatch(through_adapter(Some(2), text()), "one-member variant map");
    assert_eq!(through_adapter(None, text()).unwrap(), Mode::Fixed(4));
}

/// An encoder that writes a unit variant by hand, then whatever follows,
/// and its end when `end` is set.
struct HandWritten {
    members: usize,
    follow: bool,
    end: bool,
}

impl Encode for HandWritten {
    fn encode(
        &self,
        path: &ModelPath<'_>,
        writer: &mut dyn ValueWriter,
    ) -> Result<(), purrdf_model::ModelError> {
        writer.write(
            path,
            Event::Begin {
                kind: Compound::Variant {
                    name: Cow::Borrowed("Off"),
                    ordinal: None,
                    shape: purrdf_model::VariantShape::Unit,
                },
                members: Some(self.members),
            },
        )?;
        if self.follow {
            writer.write(path, Event::Scalar(Scalar::Unsigned(5)))?;
        }
        if self.end {
            writer.write(path, Event::End)?;
        }
        Ok(())
    }
}

/// A hand-written unit variant that declares members, or writes a value
/// before its end, is refused rather than emitting `["Off",5]`. The derived
/// unit variant in the same position is written.
#[test]
fn the_enum_writer_refuses_a_hand_written_unit_variant_with_a_payload() {
    let json = Json::default();
    let mut out = Vec::new();
    encode(&json, &vec![Mode::Off, Mode::Off], &mut out).unwrap();
    assert_eq!(out, br#"["Off","Off"]"#);
    for (members, follow, expected) in [
        (1, false, "unit variant without members"),
        (0, true, "end of unit variant"),
    ] {
        let mut out = Vec::new();
        let value = vec![HandWritten {
            members,
            follow,
            end: true,
        }];
        let error = encode(&json, &value, &mut out).unwrap_err();
        assert!(
            matches!(error.kind(), ModelErrorKind::Mismatch { expected: found } if *found == expected),
            "{error:?}"
        );
    }
    let mut out = Vec::new();
    let value = vec![HandWritten {
        members: 0,
        follow: false,
        end: true,
    }];
    encode(&json, &value, &mut out).unwrap();
    assert_eq!(out, br#"["Off"]"#);
}

/// A root unit variant whose end is never written is refused at completion,
/// although its begin already reached the inner writer as a complete scalar.
/// The same variant with its end is written.
#[test]
fn the_enum_writer_refuses_a_root_unit_variant_without_its_end() {
    let json = Json::default();
    let unended = HandWritten {
        members: 0,
        follow: false,
        end: false,
    };
    let error = encode(&json, &unended, &mut Vec::new()).unwrap_err();
    assert!(
        matches!(
            error.kind(),
            ModelErrorKind::Mismatch {
                expected: "complete external enum value"
            }
        ),
        "{error:?}"
    );
    let ended = HandWritten {
        members: 0,
        follow: false,
        end: true,
    };
    let mut out = Vec::new();
    encode(&json, &ended, &mut out).unwrap();
    assert_eq!(out, br#""Off""#);
}

/// An event the enum adapter refuses before the JSON writer sees it still
/// ends the stream: a later completion fails although the JSON value already
/// written is complete. The same stream without the refused event finishes.
#[test]
fn a_refused_enum_event_makes_the_json_writer_terminal() {
    let json = Json::default();
    let p = ModelPath::root();
    for refuse in [false, true] {
        let mut out = Vec::new();
        let mut writer = json.writer(&mut out).unwrap();
        writer.write(&p, Event::Scalar(Scalar::Bool(true))).unwrap();
        if refuse {
            let tagged = Event::Begin {
                kind: Compound::TaggedVariant {
                    name: Cow::Borrowed("Off"),
                    ordinal: None,
                    shape: purrdf_model::VariantShape::Unit,
                    tag: EnumTag::Internal { tag: "kind" },
                },
                members: Some(0),
            };
            writer.write(&p, tagged).unwrap_err();
            writer.finish(&p).unwrap_err();
            assert!(writer.write(&p, Event::End).is_err());
        } else {
            writer.finish(&p).unwrap();
        }
    }
}

/// A discarding writer whose document account already holds the wrapped
/// codec's own storage.
struct Discard(Account);

impl DocumentStorage for Discard {
    type Admission = Ceiling;

    fn document_memory<T, E>(
        &mut self,
        body: impl FnOnce(&mut Memory<'_, Ceiling>) -> Result<T, E>,
    ) -> Result<T, E> {
        self.0.document_memory(body)
    }
}

impl ValueWriter for Discard {
    fn write(&mut self, _: &ModelPath<'_>, _: Event<'_>) -> Result<(), purrdf_model::ModelError> {
        Ok(())
    }

    fn finish(&mut self, _: &ModelPath<'_>) -> Result<(), purrdf_model::ModelError> {
        Ok(())
    }
}

/// The enum adapters admit their frame stacks through the wrapped codec's
/// document account. When the codec's own storage already fills the ceiling,
/// the adapter's first frame is a storage refusal; under a higher ceiling the
/// same value is written and read, and the account returns to the codec's own
/// storage once the root value completes.
#[test]
fn the_enum_adapters_charge_their_frames_to_the_document_account() {
    const HELD: usize = 100;
    let storage = |error: &purrdf_model::ModelError| {
        assert!(
            matches!(error.kind(), ModelErrorKind::Storage(_)),
            "{error:?}"
        );
    };
    let text = || Scalar::Text(Cow::Borrowed("Fixed"));
    let p = ModelPath::root();
    let (full, _) = through_adapter_within(Some(1), text(), holding(HELD, HELD));
    storage(&full.unwrap_err());
    let (read, live) = through_adapter_within(Some(1), text(), holding(HELD, HELD * 2));
    assert_eq!(read.unwrap(), Mode::Fixed(4));
    assert_eq!(live, HELD);

    let mut full = purrdf_model::ExternalEnumWriter::new(Discard(holding(HELD, HELD)));
    storage(&Mode::Fixed(4).encode(&p, &mut full).unwrap_err());
    let mut room = purrdf_model::ExternalEnumWriter::new(Discard(holding(HELD, HELD * 2)));
    Mode::Fixed(4).encode(&p, &mut room).unwrap();
    room.finish(&p).unwrap();
    assert_eq!(room.get_ref().0.live(), HELD);
}

/// Inserting under a present key replaces its value, returns the value it
/// replaced and adds no entry; entries stay in key order whatever the
/// insertion order.
#[test]
fn an_ordered_map_insertion_replaces_a_present_key_and_keeps_key_order() {
    let p = ModelPath::root();
    let mut map = OrderedMap::<u8, u8>::default();
    assert_eq!(map.insert(&p, 2, 20).unwrap(), None);
    assert_eq!(map.insert(&p, 1, 10).unwrap(), None);
    assert_eq!(map.insert(&p, 2, 21).unwrap(), Some(20));
    assert_eq!(
        map.iter()
            .map(|(key, value)| (*key, *value))
            .collect::<Vec<_>>(),
        [(1, 10), (2, 21)]
    );
}

/// A value the writer accepts is a value the reader accepts: both count item
/// depth with the scalar leaf included. `containers` sequences wrap one `u8`.
struct Nest(usize, bool);

impl Encode for Nest {
    fn encode(
        &self,
        path: &ModelPath<'_>,
        writer: &mut dyn ValueWriter,
    ) -> Result<(), purrdf_model::ModelError> {
        if self.0 == 0 {
            return if self.1 {
                u128::MAX.encode(path, writer)
            } else {
                0_u8.encode(path, writer)
            };
        }
        writer.write(
            path,
            Event::Begin {
                kind: Compound::Sequence,
                members: Some(1),
            },
        )?;
        Self(self.0 - 1, self.1).encode(&path.index(0), writer)?;
        writer.write(path, Event::End)
    }
}

#[test]
fn cbor_writer_and_reader_agree_on_item_depth_with_the_scalar_leaf() {
    use purrdf_lex::cbor::{Limits, decode as lex_decode};
    let defaults = Limits::DEFAULT.max_depth;
    for limit in [8_usize, defaults] {
        let limits = Limits { max_depth: limit };
        let codec = Cbor::new(limits);
        // `limit - 1` containers around a scalar is an item at depth `limit`.
        // A bignum leaf is a tag over a byte string: one level deeper.
        for (containers, bignum) in [(limit - 1, false), (limit - 2, true)] {
            let mut accepted = Vec::new();
            encode(&codec, &Nest(containers, bignum), &mut accepted).unwrap();
            lex_decode(&accepted, limits).unwrap();
            // One more level is refused by the writer, as the reader would.
            let refused =
                encode(&codec, &Nest(containers + 1, bignum), &mut Vec::new()).unwrap_err();
            assert!(matches!(refused.kind(), ModelErrorKind::Mismatch { .. }));
            let mut over = Vec::new();
            encode(
                &Cbor::new(Limits {
                    max_depth: limit + 1,
                }),
                &Nest(containers + 1, bignum),
                &mut over,
            )
            .unwrap();
            lex_decode(&over, limits).unwrap_err();
        }
    }
}
