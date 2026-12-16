// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! A downstream-style configuration through both sides of the typed codec.

use std::borrow::Cow;

use purrdf_hash::error::ErrorValue;
use purrdf_model::{
    Codec, Compound, Decode, Describe, Description, Encode, Event, InputLimits, Model, ModelError,
    ModelErrorKind, ModelPath, OrderedMap, PathSegment, ReadHint, Scalar, Shape, TemporalKind,
    ValueReader, ValueWriter, cbor::Cbor, check_encoding, decode, encode, json::Json,
};
use purrdf_testkit::error_capture::Capture;
use purrdf_toml::Bounds;
use purrdf_toml::typed::{LocalDate, LocalDateTime, LocalTime, OffsetDateTime, Toml};

// Keep this consumer independent of a particular derive implementation.
macro_rules! record {
    ($name:ident { $($field:ident : $ty:ty => $key:literal $(= $default:expr)?),* $(,)? }) => {
        #[derive(Debug, PartialEq)]
        struct $name { $($field: $ty),* }

        impl Describe for $name {
            fn describe() -> Description {
                Description { name: Some(stringify!($name)), shape: Shape::Record(&[]) }
            }
        }

        impl Encode for $name {
            fn encode(&self, path: &ModelPath<'_>, writer: &mut dyn ValueWriter) -> Result<(), ModelError> {
                writer.write(path, Event::Begin { kind: Compound::Record, members: None })?;
                $(
                    let field = path.field($key);
                    writer.write(&field, Event::Field(Cow::Borrowed($key)))?;
                    self.$field.encode(&field, writer)?;
                )*
                writer.write(path, Event::End)
            }
        }

        impl<'de> Decode<'de> for $name {
            fn decode(path: &ModelPath<'_>, reader: &mut dyn ValueReader<'de>) -> Result<Self, ModelError> {
                if !matches!(reader.read(path, ReadHint::Value(Self::describe().shape))?,
                    Some(Event::Begin { kind: Compound::Record, .. })) {
                    return Err(ModelError::mismatch(path, "configuration record"));
                }
                $(let mut $field: Option<$ty> = None;)*
                loop {
                    match reader.read(path, ReadHint::Field)? {
                        Some(Event::Field(key)) => match key.as_ref() {
                            $($key => $field = Some(<$ty>::decode(&path.field($key), reader)?),)*
                            _ => return Err(ModelError::mismatch(&path.key(&key), "known configuration field")),
                        },
                        Some(Event::End) => break,
                        _ => return Err(ModelError::mismatch(path, "configuration field")),
                    }
                }
                Ok(Self { $($field: record!(@finish $field path $key $($default)?)),* })
            }
        }
    };
    (@finish $field:ident $path:ident $key:literal $default:expr) => { $field.unwrap_or($default) };
    (@finish $field:ident $path:ident $key:literal) => {
        $field.ok_or_else(|| ModelError::mismatch(&$path.field($key), "required configuration field"))?
    };
}

record!(Empty {});
record!(Server { tags: Vec<String> => "quoted.key", empty: Empty => "empty", jobs: Vec<Job> => "jobs" });
record!(Job {
    name: String => "name",
    count: u16 => "count",
    rate: f64 => "rate",
    at: OffsetDateTime => "at",
    local: LocalDateTime => "local",
    date: LocalDate => "date",
    clock: LocalTime => "clock",
});
record!(Config {
    note: Option<String> => "note" = None,
    server: Server => "server",
});
record!(Values { values: Vec<Option<u8>> => "values" });
record!(OptionField { a: Option<u8> => "a" = None });

const LIMITS: InputLimits = InputLimits { max_bytes: 4_096 };
const LIMITS_LARGE: InputLimits = InputLimits { max_bytes: 1 << 20 };
const SOURCE: &[u8] = br#"# retained only by the source reconstruction API
server."quoted.key" = ["worker", "\u007f"]
server.empty = {}

[[server.jobs]]
name = "daily"
count = 2
rate = 0.00000000012
at = 1979-05-27T07:32:00.123456789123-07:00
local = 1979-05-27 07:32:00.123456789123
date = 1979-05-27
clock = 07:32

[[server.jobs]]
name = "weekly"
count = 1
rate = 0.5
at = 2001-02-03T04:05:06Z
local = 2001-02-03T04:05:06.700
date = 2001-02-03
clock = 04:05:06.007
"#;

#[test]
fn json_and_cbor_require_an_explicit_temporal_representation() {
    #[derive(Debug, Model, PartialEq)]
    struct NativeSchedule {
        local: LocalDateTime,
    }

    #[derive(Debug, Model, PartialEq)]
    struct TextSchedule {
        local: String,
    }

    fn check(codec: &impl Codec, native: &NativeSchedule, text: &TextSchedule) {
        let probe = check_encoding(codec, native).unwrap_err();
        assert_eq!(probe.path().unwrap(), &[PathSegment::Field("local")]);
        check_encoding(codec, text).unwrap();
        let mut output = Vec::new();
        let refusal = encode(codec, native, &mut output).unwrap_err();
        assert_eq!(refusal.path().unwrap(), &[PathSegment::Field("local")]);
        assert!(matches!(
            refusal.kind(),
            ModelErrorKind::Mismatch { expected } if expected.contains("temporal")
        ));

        output.clear();
        encode(codec, text, &mut output).unwrap();
        let recovered: TextSchedule = decode(codec, &output, LIMITS).unwrap();
        assert_eq!(&recovered, text);
        assert_eq!(
            recovered.local.parse::<LocalDateTime>().unwrap(),
            native.local
        );
    }

    let native: NativeSchedule = decode(
        &Toml::default(),
        b"local = 1979-05-27T07:32:00.123456789123\n",
        LIMITS,
    )
    .unwrap();
    let text = TextSchedule {
        local: native.local.as_str().to_owned(),
    };
    check(&Json::default(), &native, &text);
    check(&Cbor::default(), &native, &text);
}

#[test]
fn derived_positional_defaults_apply_only_to_omitted_members() {
    #[derive(Debug, Model, PartialEq)]
    struct Pair(u8, #[model(default)] bool);

    #[derive(Debug, Model, PartialEq)]
    struct Single(#[model(default)] u8);

    #[derive(Debug, Model, PartialEq)]
    struct PositionalConfig {
        pair: Pair,
        single: Single,
    }

    let codec = Toml::default();
    let omitted = b"pair = [7]\nsingle = 3\n";
    assert_eq!(
        decode::<PositionalConfig>(&codec, omitted, LIMITS).unwrap(),
        PositionalConfig {
            pair: Pair(7, false),
            single: Single(3)
        }
    );
    let present = b"pair = [7, true]\nsingle = 3\n";
    let config: PositionalConfig = decode(&codec, present, LIMITS).unwrap();
    assert_eq!(
        config,
        PositionalConfig {
            pair: Pair(7, true),
            single: Single(3)
        }
    );
    let mut output = Vec::new();
    encode(&codec, &config, &mut output).unwrap();
    assert_eq!(
        decode::<PositionalConfig>(&codec, &output, LIMITS).unwrap(),
        config
    );
}

#[test]
fn fresh_toml_round_trips_nested_configuration_and_exact_temporal_kinds() {
    let codec = Toml::default();
    let config: Config = decode(&codec, SOURCE, LIMITS).unwrap();
    assert_eq!(config.note, None);
    assert_eq!(config.server.tags, ["worker", "\u{7f}"]);
    let [first, second] = config.server.jobs.as_slice() else {
        panic!("both authored tables belong to the array");
    };
    assert_eq!((first.name.as_str(), first.count), ("daily", 2));
    assert_eq!(first.rate, 1.2e-10);
    assert_eq!(second.name, "weekly");
    assert_eq!(first.at.as_str(), "1979-05-27T07:32:00.123456789123-07:00");
    assert_eq!(first.local.as_str(), "1979-05-27 07:32:00.123456789123");
    assert_eq!(first.date.as_str(), "1979-05-27");
    assert_eq!(first.clock.as_str(), "07:32:00");

    let mut output = Vec::new();
    encode(&codec, &config, &mut output).unwrap();
    let text = std::str::from_utf8(&output).unwrap();
    assert!(text.contains("\"server\".\"quoted.key\" = [\"worker\", \"\\u007f\"]"));
    assert!(text.contains("\"server\".\"empty\" = {}"));
    assert_eq!(text.matches("[[\"server\".\"jobs\"]]").count(), 2);
    assert!(!text.contains("\"note\""));
    let reread = decode::<Config>(&codec, &output, LIMITS)
        .unwrap_or_else(|error| panic!("{error:?} when decoding generated TOML:\n{text}"));
    assert_eq!(reread, config);

    let mut another = Vec::new();
    encode(&codec, &config, &mut another).unwrap();
    assert_eq!(output, another);
}

#[test]
fn explicit_null_array_member_refuses_at_its_path_and_neighbors_round_trip() {
    let codec = Toml::default();
    let mut output = Vec::new();
    let invalid = Values {
        values: vec![Some(1), None],
    };
    let error = encode(&codec, &invalid, &mut output).unwrap_err();
    assert_eq!(
        error.path().unwrap(),
        [PathSegment::Field("values"), PathSegment::Index(1)]
    );
    assert!(
        matches!(error.kind(), ModelErrorKind::Mismatch { expected } if expected.contains("null"))
    );
    assert_eq!(output, b"");

    for values in [vec![Some(1), Some(2)], Vec::new()] {
        let model = Values { values };
        output.clear();
        encode(&codec, &model, &mut output).unwrap();
        assert_eq!(decode::<Values>(&codec, &output, LIMITS).unwrap(), model);
    }
    assert_eq!(output, b"\"values\" = []\n");
}

#[test]
fn transparent_options_do_not_use_toml_depth() {
    let codec = Toml::new(Bounds {
        max_depth: 1,
        ..Bounds::standard()
    });
    let mut bytes = Vec::new();
    let model = OptionField { a: Some(7) };
    encode(&codec, &model, &mut bytes).unwrap();
    assert_eq!(
        decode::<OptionField>(&codec, &bytes, LIMITS).unwrap(),
        model
    );

    let mut refused = Vec::new();
    let deeper = Values {
        values: vec![Some(7)],
    };
    assert!(encode(&codec, &deeper, &mut refused).is_err());
    assert_eq!(refused, b"");
    assert!(decode::<Values>(&codec, b"values = [7]", LIMITS).is_err());
}

#[test]
fn declared_member_count_is_checked_before_output() {
    struct Counted(usize);
    impl Encode for Counted {
        fn encode(
            &self,
            path: &ModelPath<'_>,
            writer: &mut dyn ValueWriter,
        ) -> Result<(), ModelError> {
            writer.write(
                path,
                Event::Begin {
                    kind: Compound::Record,
                    members: Some(self.0),
                },
            )?;
            let field = path.field("a");
            writer.write(&field, Event::Field("a".into()))?;
            7_u8.encode(&field, writer)?;
            writer.write(path, Event::End)
        }
    }
    let codec = Toml::default();
    let mut bytes = Vec::new();
    let error = encode(&codec, &Counted(2), &mut bytes).unwrap_err();
    assert!(
        matches!(error.kind(), ModelErrorKind::Mismatch { expected } if expected.contains("declared members"))
    );
    assert_eq!(bytes, b"");
    encode(&codec, &Counted(1), &mut bytes).unwrap();
    assert_eq!(
        decode::<OptionField>(&codec, &bytes, LIMITS).unwrap().a,
        Some(7)
    );
}

#[test]
fn a_map_null_cannot_erase_its_explicit_key() {
    struct Entry(Option<u8>);
    impl Encode for Entry {
        fn encode(
            &self,
            path: &ModelPath<'_>,
            writer: &mut dyn ValueWriter,
        ) -> Result<(), ModelError> {
            writer.write(
                path,
                Event::Begin {
                    kind: Compound::Map,
                    members: Some(1),
                },
            )?;
            let key = path.key("a");
            "a".encode(&key, writer)?;
            self.0.encode(&key, writer)?;
            writer.write(path, Event::End)
        }
    }
    let codec = Toml::default();
    let mut bytes = Vec::new();
    let error = encode(&codec, &Entry(None), &mut bytes).unwrap_err();
    assert_eq!(error.path().unwrap(), [PathSegment::Key("a".into())]);
    assert_eq!(bytes, b"");
    encode(&codec, &Entry(Some(7)), &mut bytes).unwrap();
    assert_eq!(
        decode::<OptionField>(&codec, &bytes, LIMITS).unwrap().a,
        Some(7)
    );
}

#[test]
fn caller_temporal_text_is_admitted_before_normalization() {
    struct Time<'a>(&'a str);
    impl Encode for Time<'_> {
        fn encode(
            &self,
            path: &ModelPath<'_>,
            writer: &mut dyn ValueWriter,
        ) -> Result<(), ModelError> {
            writer.write(
                path,
                Event::Begin {
                    kind: Compound::Record,
                    members: Some(1),
                },
            )?;
            let field = path.field("value");
            writer.write(&field, Event::Field("value".into()))?;
            writer.write(
                &field,
                Event::Scalar(Scalar::Temporal {
                    kind: TemporalKind::LocalTime,
                    text: self.0.into(),
                }),
            )?;
            writer.write(path, Event::End)
        }
    }
    let codec = Toml::new(Bounds {
        max_model_bytes: 4_096,
        ..Bounds::standard()
    });
    let long = format!("07:32:00.{}", "5".repeat(8_192));
    let mut bytes = Vec::new();
    let error = encode(&codec, &Time(&long), &mut bytes).unwrap_err();
    assert!(matches!(error.kind(), ModelErrorKind::Storage(_)));
    assert_eq!(error.path().unwrap(), [PathSegment::Field("value")]);
    assert_eq!(bytes, b"");
    encode(&codec, &Time("07:32:00.555"), &mut bytes).unwrap();
    assert_eq!(bytes, b"\"value\" = 07:32:00.555\n");
}

#[test]
fn output_ceiling_admits_exactly_the_document_and_no_more() {
    // `{a: 42}` is the nine bytes `"a" = 42\n`.
    let document = b"\"a\" = 42\n";
    let model = OptionField { a: Some(42) };
    let bounded = |bytes: u64| {
        Toml::new(Bounds {
            max_source_bytes: bytes,
            ..Bounds::standard()
        })
    };
    let mut refused = Vec::new();
    let error = encode(&bounded(8), &model, &mut refused).unwrap_err();
    let ModelErrorKind::Malformed { cause, .. } = error.kind() else {
        panic!("the output ceiling is a malformed-model refusal");
    };
    let seen = Capture::read(cause.as_ref());
    assert_eq!(seen.code, "toml-typed-limit");
    assert!(matches!(
        seen.field("resource"),
        ErrorValue::Code("output bytes")
    ));
    // The writer measures first, so a refused document writes nothing.
    assert_eq!(refused, [] as [u8; 0]);
    let mut written = Vec::new();
    encode(&bounded(9), &model, &mut written).unwrap();
    assert_eq!(written, document);
}

record!(Wide { wide: Vec<u8> => "kkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkk" });
record!(Row { name: String => "name", value: u8 => "value" });
record!(Rows { rows: Vec<Row> => "rows", wide: Wide => "outer_table_name" });

#[test]
fn a_written_array_is_never_stranded_by_the_reader_bounds() {
    // The parser retains each element's full address, so an array under a long
    // key costs the reader more than the writer's own storage.
    let codec = Toml::new(Bounds {
        max_model_bytes: 16 * 1024,
        ..Bounds::standard()
    });
    let (mut written, mut refused) = (0, 0);
    for count in (0..400).step_by(7) {
        let mut bytes = Vec::new();
        let model = Wide {
            wide: vec![1; count],
        };
        if encode(&codec, &model, &mut bytes).is_ok() {
            written += 1;
            assert_eq!(decode::<Wide>(&codec, &bytes, LIMITS).unwrap(), model);
        } else {
            refused += 1;
            assert_eq!(bytes, b"");
        }
    }
    assert!(written > 0 && refused > 0);
}

#[test]
fn a_written_table_page_is_never_stranded_by_the_reader_bounds() {
    // Every header and dotted assignment repeats its keys, and the parser
    // charges each repetition.
    let codec = Toml::new(Bounds {
        max_model_bytes: 24 * 1024,
        ..Bounds::standard()
    });
    let (mut written, mut refused) = (0, 0);
    for count in (0..120).step_by(5) {
        let mut bytes = Vec::new();
        let model = Rows {
            rows: (0..count)
                .map(|n| Row {
                    name: format!("row-{n}"),
                    value: 7,
                })
                .collect(),
            wide: Wide { wide: vec![1; 3] },
        };
        if encode(&codec, &model, &mut bytes).is_ok() {
            written += 1;
            assert_eq!(decode::<Rows>(&codec, &bytes, LIMITS_LARGE).unwrap(), model);
        } else {
            refused += 1;
            assert_eq!(bytes, b"");
        }
    }
    assert!(written > 0 && refused > 0);
}

#[test]
fn a_newtype_wrapped_text_map_key_is_placed_as_the_key() {
    struct Entry;
    impl Encode for Entry {
        fn encode(
            &self,
            path: &ModelPath<'_>,
            writer: &mut dyn ValueWriter,
        ) -> Result<(), ModelError> {
            writer.write(
                path,
                Event::Begin {
                    kind: Compound::Map,
                    members: Some(1),
                },
            )?;
            let key = path.key("a");
            writer.write(
                &key,
                Event::Begin {
                    kind: Compound::Newtype,
                    members: Some(1),
                },
            )?;
            "a".encode(&key, writer)?;
            writer.write(&key, Event::End)?;
            7_u8.encode(&key, writer)?;
            writer.write(path, Event::End)
        }
    }
    let codec = Toml::default();
    let mut bytes = Vec::new();
    encode(&codec, &Entry, &mut bytes).unwrap();
    assert_eq!(
        decode::<OptionField>(&codec, &bytes, LIMITS).unwrap().a,
        Some(7)
    );
}

/// Drives the writer with a caller-chosen event sequence.
struct Script<F>(F);

impl<F: Fn(&ModelPath<'_>, &mut dyn ValueWriter) -> Result<(), ModelError>> Encode for Script<F> {
    fn encode(&self, path: &ModelPath<'_>, writer: &mut dyn ValueWriter) -> Result<(), ModelError> {
        (self.0)(path, writer)
    }
}

/// A one-field record holding `scalar`.
fn time(kind: TemporalKind, text: &'static str) -> Scalar<'static> {
    Scalar::Temporal {
        kind,
        text: text.into(),
    }
}

/// A one-field record holding the scalar.
fn field_of(scalar: fn() -> Scalar<'static>) -> impl Encode {
    Script(move |path: &ModelPath<'_>, writer: &mut dyn ValueWriter| {
        writer.write(
            path,
            Event::Begin {
                kind: Compound::Record,
                members: Some(1),
            },
        )?;
        let field = path.field("v");
        writer.write(&field, Event::Field("v".into()))?;
        writer.write(&field, Event::Scalar(scalar()))?;
        writer.write(path, Event::End)
    })
}

/// A map of `u8` values under the given key scalars.
fn map_of(keys: Vec<fn() -> Scalar<'static>>) -> impl Encode {
    Script(move |path: &ModelPath<'_>, writer: &mut dyn ValueWriter| {
        writer.write(
            path,
            Event::Begin {
                kind: Compound::Map,
                members: Some(keys.len()),
            },
        )?;
        for key in &keys {
            let place = path.key("k");
            writer.write(&place, Event::Scalar(key()))?;
            1_u8.encode(&place, writer)?;
        }
        writer.write(path, Event::End)
    })
}

#[test]
fn the_writer_refuses_what_toml_cannot_hold_and_admits_its_neighbour() {
    // Each row is (model, accepted): the first of a pair is refused, the
    // valid neighbour after it must still be written.
    let rows: Vec<(&str, Box<dyn Encode>, bool)> = vec![
        (
            "above i64",
            Box::new(field_of(|| Scalar::Signed(i128::from(i64::MAX) + 1))),
            false,
        ),
        (
            "u64::MAX",
            Box::new(field_of(|| Scalar::Unsigned(u128::from(u64::MAX)))),
            false,
        ),
        (
            "i64::MAX",
            Box::new(field_of(|| Scalar::Signed(i128::from(i64::MAX)))),
            true,
        ),
        (
            "i64::MIN",
            Box::new(field_of(|| Scalar::Signed(i128::from(i64::MIN)))),
            true,
        ),
        (
            "time text as a date",
            Box::new(field_of(|| time(TemporalKind::LocalDate, "07:32:00"))),
            false,
        ),
        (
            "a day that does not exist",
            Box::new(field_of(|| time(TemporalKind::LocalDate, "2023-02-29"))),
            false,
        ),
        (
            "the leap day",
            Box::new(field_of(|| time(TemporalKind::LocalDate, "2024-02-29"))),
            true,
        ),
        (
            "time text as a time",
            Box::new(field_of(|| time(TemporalKind::LocalTime, "07:32:00"))),
            true,
        ),
        (
            "integer map key",
            Box::new(map_of(vec![|| Scalar::Signed(1)])),
            false,
        ),
        (
            "text map key",
            Box::new(map_of(vec![|| Scalar::Text("a".into())])),
            true,
        ),
        (
            "char map key",
            Box::new(map_of(vec![|| Scalar::Char('a')])),
            true,
        ),
        (
            "repeated map key",
            Box::new(map_of(vec![|| Scalar::Text("a".into()), || {
                Scalar::Text("a".into())
            }])),
            false,
        ),
        (
            "distinct map keys",
            Box::new(map_of(vec![|| Scalar::Text("a".into()), || {
                Scalar::Text("b".into())
            }])),
            true,
        ),
    ];
    for (name, model, accepted) in rows {
        let mut bytes = Vec::new();
        let result = encode(&Toml::default(), &*model, &mut bytes);
        assert_eq!(result.is_ok(), accepted, "{name}");
        match result {
            Ok(()) => assert!(!bytes.is_empty(), "{name}"),
            Err(error) => {
                assert!(
                    matches!(error.kind(), ModelErrorKind::Mismatch { .. }),
                    "{name}"
                );
                assert!(bytes.is_empty(), "{name} wrote bytes before refusing");
            }
        }
    }
    let mut bytes = Vec::new();
    let error = encode(
        &Toml::default(),
        &map_of(vec![|| Scalar::Text("a".into()), || {
            Scalar::Text("a".into())
        }]),
        &mut bytes,
    )
    .unwrap_err();
    assert_eq!(error.path().unwrap(), [PathSegment::Key("a".into())]);
    assert!("2023-02-29".parse::<LocalDate>().is_err());
    assert!("2024-02-29".parse::<LocalDate>().is_ok());
    assert!("07:32:00".parse::<LocalDate>().is_err());
}

record!(Single { a: f32 => "a" });

#[test]
fn the_reader_refuses_out_of_range_numbers_and_admits_the_boundary() {
    let codec = Toml::default();
    for (source, accepted) in [
        ("a = -1", false),
        ("a = 0", true),
        ("a = 1", true),
        ("a = 255", true),
    ] {
        let result = decode::<OptionField>(&codec, source.as_bytes(), LIMITS);
        assert_eq!(result.is_ok(), accepted, "u8 from {source}");
    }
    for (source, accepted) in [
        ("a = 1e39", false),
        ("a = -1e39", false),
        ("a = 3.4028235e38", true),
        ("a = -3.4028235e38", true),
        ("a = inf", true),
    ] {
        let result = decode::<Single>(&codec, source.as_bytes(), LIMITS);
        assert_eq!(result.is_ok(), accepted, "f32 from {source}");
    }
    let max = decode::<Single>(&codec, b"a = 3.4028235e38", LIMITS).unwrap();
    assert_eq!(max.a, f32::MAX);
}

#[derive(Model, Debug, PartialEq)]
enum Step {
    Stop,
    Wait(u32),
    Move(i8, i8),
    Say { text: String },
}

#[derive(Model, Debug, PartialEq)]
struct Plan {
    steps: OrderedMap<String, Step>,
    gates: OrderedMap<Gate, u8>,
}

#[derive(Model, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Gate {
    Open,
    Shut,
}

/// Every variant shape uses the external representation in TOML, a unit
/// variant also keys a table, and the document reads back to the same value.
#[test]
fn derived_enum_variants_round_trip_in_their_external_toml_form() {
    let plan = Plan {
        steps: OrderedMap::from_entries(
            &ModelPath::root(),
            [
                ("a", Step::Stop),
                ("b", Step::Wait(5)),
                ("c", Step::Move(-1, 2)),
                (
                    "d",
                    Step::Say {
                        text: "hi".to_owned(),
                    },
                ),
            ]
            .map(|(key, step)| (key.to_owned(), step)),
        )
        .unwrap(),
        gates: OrderedMap::from_entries(&ModelPath::root(), [(Gate::Shut, 0), (Gate::Open, 1)])
            .unwrap(),
    };
    let toml = Toml::default();
    let mut out = Vec::new();
    encode(&toml, &plan, &mut out).unwrap();
    assert_eq!(
        std::str::from_utf8(&out).unwrap(),
        concat!(
            "\"gates\".\"Open\" = 1\n",
            "\"gates\".\"Shut\" = 0\n",
            "\"steps\".\"a\" = \"Stop\"\n",
            "\"steps\".\"b\".\"Wait\" = 5\n",
            "\"steps\".\"c\".\"Move\" = [-1, 2]\n",
            "\"steps\".\"d\".\"Say\".\"text\" = \"hi\"\n",
        )
    );
    let limits = InputLimits {
        max_bytes: out.len(),
    };
    assert_eq!(decode::<Plan>(&toml, &out, limits).unwrap(), plan);
}
