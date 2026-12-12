// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Typed JSON and CBOR behavior at the model and wire boundaries.
use std::{borrow::Cow, error::Error as _};

use purrdf_model::{
    Codec, Compound, Describe, Event, InputLimits, ModelPath, PathSegment, ReadHint, Scalar, Shape,
    ValueReader, ValueWriter, cbor::Cbor, decode, encode, json::Json,
};

fn read<'de, T: purrdf_model::Decode<'de>>(
    codec: &impl Codec,
    input: &'de [u8],
) -> Result<T, purrdf_model::ModelError> {
    decode(codec, input, InputLimits { max_bytes: 128 })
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
