// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! A downstream configuration with borrowed data and explicit model mappings.

use std::borrow::Cow;
use std::marker::PhantomData;

use purrdf_model as renamed_runtime;

use renamed_runtime::{
    Compound, Decode, Describe, Description, Encode, EnumTag, Event, Model, ModelError, ModelPath,
    ReadHint, Scalar, Shape, ValueReader, ValueWriter, VariantShape,
};
#[cfg(test)]
use renamed_runtime::{EncodeRecord, PathSegment, RecordMember, VariantPayload};

/// Application configuration with borrowed labels and typed service limits.
#[derive(Debug, Model, PartialEq)]
#[model(crate = crate::renamed_runtime)]
pub struct Configuration<'host, 'label, T, const N: usize>
where
    T: Clone,
{
    #[model(rename = "host", alias = "server")]
    endpoint: &'host str,
    label: &'label str,
    #[model(flatten)]
    limits: Limits<T>,
    mode: Mode<T>,
    #[model(default = initial_timeout, with = seconds)]
    timeout: Seconds,
    #[model(skip)]
    _local: PhantomData<[u8; N]>,
}

#[derive(Debug, Model, PartialEq)]
#[model(crate = crate::renamed_runtime)]
struct Limits<T> {
    #[model(alias = "cap")]
    limit: T,
    #[model(default)]
    burst: Option<u32>,
}

#[derive(Debug, Model, PartialEq)]
#[model(crate = crate::renamed_runtime, tag = "kind", content = "arguments")]
enum Mode<T> {
    Off,
    #[model(rename = "fixed", alias = "constant")]
    Fixed(T),
    Batch(T, u8),
    Named {
        count: T,
    },
}

#[derive(Debug, PartialEq)]
struct Seconds(u32);

const fn initial_timeout() -> Seconds {
    Seconds(15)
}

mod seconds {
    use super::{
        Decode, Describe, Description, Encode, ModelError, ModelPath, Seconds, ValueReader,
        ValueWriter,
    };

    pub(super) fn describe() -> Description {
        u32::describe()
    }

    pub(super) fn encode(
        value: &Seconds,
        path: &ModelPath<'_>,
        writer: &mut dyn ValueWriter,
    ) -> Result<(), ModelError> {
        value.0.encode(path, writer)
    }

    pub(super) fn decode(
        path: &ModelPath<'_>,
        reader: &mut dyn ValueReader<'_>,
    ) -> Result<Seconds, ModelError> {
        u32::decode(path, reader).map(Seconds)
    }
}

struct EventInput<I>(I);

impl<'de, I: Iterator<Item = Event<'de>>> ValueReader<'de> for EventInput<I> {
    fn read(&mut self, _: &ModelPath<'_>, _: ReadHint) -> Result<Option<Event<'de>>, ModelError> {
        Ok(self.0.next())
    }
}

#[derive(Default)]
struct Output {
    #[cfg(test)]
    events: usize,
    fields: Vec<String>,
    variants: Vec<(String, EnumTag)>,
    numbers: Vec<u128>,
}

impl ValueWriter for Output {
    fn write(&mut self, _: &ModelPath<'_>, event: Event<'_>) -> Result<(), ModelError> {
        #[cfg(test)]
        {
            self.events += 1;
        }
        match event {
            Event::Field(name) => self.fields.push(name.into_owned()),
            Event::Begin {
                kind: Compound::TaggedVariant { name, tag, .. },
                ..
            } => {
                self.variants.push((name.into_owned(), tag));
            }
            Event::Scalar(Scalar::Unsigned(number)) => self.numbers.push(number),
            _ => {}
        }
        Ok(())
    }

    fn finish(&mut self, _: &ModelPath<'_>) -> Result<(), ModelError> {
        Ok(())
    }
}

const MODE_TAG: EnumTag = EnumTag::Adjacent {
    tag: "kind",
    content: "arguments",
};

const fn record<const N: usize>() -> Event<'static> {
    Event::Begin {
        kind: Compound::Record,
        members: Some(N),
    }
}

fn field(name: &str) -> Event<'_> {
    Event::Field(Cow::Borrowed(name))
}

fn text(value: &str) -> Event<'_> {
    Event::Scalar(Scalar::Text(Cow::Borrowed(value)))
}

const fn number(value: u128) -> Event<'static> {
    Event::Scalar(Scalar::Unsigned(value))
}

fn fixed(name: &str) -> Event<'_> {
    Event::Begin {
        kind: Compound::TaggedVariant {
            name: Cow::Borrowed(name),
            ordinal: Some(1),
            shape: VariantShape::Newtype,
            tag: MODE_TAG,
        },
        members: Some(1),
    }
}

fn read_config<'input: 'host + 'label, 'host, 'label>(
    input: impl Iterator<Item = Event<'input>>,
) -> Result<Configuration<'host, 'label, u64, 5>, ModelError> {
    Configuration::decode(&ModelPath::root(), &mut EventInput(input))
}

fn main() -> Result<(), ModelError> {
    let host = String::from("edge.example.org");
    let label = String::from("primary");
    let input = [
        record::<4>(),
        field("cap"),
        number(128),
        field("mode"),
        fixed("constant"),
        number(4),
        Event::End,
        field("label"),
        text(&label),
        field("server"),
        text(&host),
        Event::End,
    ];
    let config = read_config(input.into_iter())?;
    assert!(std::ptr::eq(config.endpoint.as_ptr(), host.as_ptr()));
    assert!(std::ptr::eq(config.label.as_ptr(), label.as_ptr()));
    assert_eq!(
        config.limits,
        Limits {
            limit: 128,
            burst: None
        }
    );
    assert_eq!(config.mode, Mode::Fixed(4));
    assert_eq!(config.timeout, Seconds(15));
    let mut output = Output::default();
    config.encode(&ModelPath::root(), &mut output)?;
    assert_eq!(
        output.fields,
        ["host", "label", "limit", "burst", "mode", "timeout"]
    );
    assert_eq!(output.variants, [(String::from("fixed"), MODE_TAG)]);
    assert_eq!(output.numbers, [128, 4, 15]);
    assert!(matches!(
        Configuration::<u64, 5>::describe().shape,
        Shape::MappedRecord(_)
    ));
    Ok(())
}

#[test]
fn borrowed_generic_configuration_rounds_through_model_events() -> Result<(), ModelError> {
    main()
}

#[test]
fn canonical_and_alias_share_one_presence_slot() {
    let input = [
        record::<2>(),
        field("host"),
        text("edge.example.org"),
        field("server"),
        text("alternate.example.org"),
        Event::End,
    ];
    let issue = read_config(input.into_iter()).expect_err("canonical and alias are one field");
    assert_eq!(issue.path(), Ok([PathSegment::Field("host")].as_slice()));
}

#[test]
fn custom_wire_value_converts_a_present_field() -> Result<(), ModelError> {
    let input = [
        record::<5>(),
        field("host"),
        text("edge.example.org"),
        field("label"),
        text("primary"),
        field("limit"),
        number(128),
        field("mode"),
        fixed("fixed"),
        number(4),
        Event::End,
        field("timeout"),
        number(2),
        Event::End,
    ];
    assert_eq!(read_config(input.into_iter())?.timeout, Seconds(2));
    Ok(())
}

#[test]
fn flattened_name_collisions_refuse_before_field_values() {
    #[derive(Debug, Model)]
    #[model(crate = crate::renamed_runtime)]
    struct Child {
        #[model(alias = "sh\u{61}r\x65d")]
        separate: bool,
    }
    #[derive(Debug, Model)]
    #[model(crate = crate::renamed_runtime)]
    struct Parent {
        shared: bool,
        #[model(flatten)]
        child: Child,
    }
    let issue = Parent::decode(&ModelPath::root(), &mut EventInput(std::iter::empty()))
        .expect_err("the schema is invalid before asking for source data");
    assert_eq!(
        issue.path(),
        Ok([PathSegment::Key(String::from("shared"))].as_slice())
    );
    let mut writer = Output::default();
    let value = Parent {
        shared: true,
        child: Child { separate: false },
    };
    assert!(value.encode(&ModelPath::root(), &mut writer).is_err());
    assert!(
        value
            .encode_fields(&ModelPath::root(), &mut writer)
            .is_err()
    );
    assert_eq!(writer.events, 0);
    value
        .child
        .encode_fields(&ModelPath::root(), &mut writer)
        .expect("the child alone has unambiguous names");
    assert_eq!(writer.fields, ["separate"]);

    #[derive(Model)]
    #[model(crate = crate::renamed_runtime, tag = "shared")]
    enum Tagged {
        Child {
            #[model(flatten)]
            child: Child,
        },
    }
    let conflict = Tagged::Child {
        child: Child { separate: true },
    };
    let issue = conflict
        .encode(&ModelPath::root(), &mut writer)
        .expect_err("an internal tag cannot also denote a flattened alias");
    assert_eq!(
        issue.path(),
        Ok([PathSegment::Key(String::from("shared"))].as_slice())
    );
    assert!(writer.variants.is_empty());
}

#[test]
fn nested_positional_types_keep_where_clauses_and_default_the_omitted_tail()
-> Result<(), ModelError> {
    #[derive(Model)]
    #[model(crate = crate::renamed_runtime)]
    struct Positions<F, const N: usize>(
        pub(crate) Vec<Vec<u32>>,
        #[model(skip)] pub (PhantomData<F>, PhantomData<[u8; N]>),
        #[model(default)] Option<u8>,
    )
    where
        F: Fn(u32) -> u32;
    let open = || Event::Begin {
        kind: Compound::Sequence,
        members: Some(1),
    };
    let input = [
        Event::Begin {
            kind: Compound::Tuple,
            members: Some(1),
        },
        open(),
        open(),
        number(9),
        Event::End,
        Event::End,
        Event::End,
    ];
    let actual = Positions::<fn(u32) -> u32, 2>::decode(
        &ModelPath::root(),
        &mut EventInput(input.into_iter()),
    )?;
    assert_eq!(actual.0, [vec![9]]);
    let (PhantomData, PhantomData) = actual.1;
    assert!(actual.2.is_none());
    Ok(())
}

#[test]
fn tag_metadata_preserves_variant_payload_shape() -> Result<(), ModelError> {
    trait Discriminant {
        const VALUE: u8;
        const FLAG: bool;
        type Repr;
    }
    struct Pair<L, R>(PhantomData<(L, R)>);
    impl Discriminant for Pair<u8, u16> {
        const VALUE: u8 = 3;
        const FLAG: bool = true;
        type Repr = u8;
    }
    type Repr<L, R> = <Pair<L, R> as Discriminant>::Repr;
    #[derive(Model)]
    #[model(crate = crate::renamed_runtime)]
    #[repr(u8)]
    enum External {
        Lower = 1 + <Pair<u8, u16> as Discriminant>::VALUE,
        Upper = 1 << 3,
        Cast = 9_u16 as Repr<u8, u16>,
        Conditional = if <Pair<u8, u16> as Discriminant>::FLAG {
            11
        } else {
            12
        },
        Comparison = if (1_u8,).0 < 2 { 13 } else { 14 },
        Matched = match <Pair<u8, u16> as Discriminant>::VALUE {
            3 => 15,
            _ => 16,
        },
        Range = match ..<Pair<u8, u16> as Discriminant>::VALUE {
            core::ops::RangeTo { end: 3 } => 17,
            _ => 18,
        },
        InclusiveRange = match ..=<Pair<u8, u16> as Discriminant>::VALUE {
            core::ops::RangeToInclusive { end: 3 } => 19,
            _ => 20,
        },
    }
    #[derive(Model)]
    #[model(crate = crate::renamed_runtime)]
    #[repr(u8)]
    enum CastComparison {
        Within = if 1_u16 as u8 <= 2 { 1 } else { 2 },
        After = 3,
    }
    #[derive(Model)]
    #[model(crate = crate::renamed_runtime, tag = "kind")]
    enum Internal {
        Named { value: u64 },
    }
    #[derive(Model)]
    #[model(crate = crate::renamed_runtime, untagged)]
    enum Untagged {
        Number(u64),
    }

    let path = ModelPath::root();
    let mut output = Output::default();
    Internal::Named { value: 7 }.encode(&path, &mut output)?;
    Untagged::Number(8).encode(&path, &mut output)?;
    assert_eq!(output.fields, ["value"]);
    assert_eq!(output.numbers, [7, 8]);
    assert_eq!(
        output.variants,
        [
            ("Named".to_owned(), EnumTag::Internal { tag: "kind" }),
            ("Number".to_owned(), EnumTag::Untagged),
        ]
    );

    let input = [
        Event::Begin {
            kind: Compound::Variant {
                name: Cow::Borrowed("Upper"),
                ordinal: Some(1),
                shape: VariantShape::Unit,
            },
            members: Some(0),
        },
        Event::End,
    ];
    let mut reader = EventInput(input.into_iter());
    assert!(matches!(
        External::decode(&path, &mut reader)?,
        External::Upper
    ));
    assert!(matches!(
        External::describe().shape,
        Shape::Enum([_, _, _, _, _, _, _, _])
    ));
    assert!(matches!(
        CastComparison::describe().shape,
        Shape::Enum([_, _])
    ));
    Ok(())
}

#[cfg(test)]
#[allow(
    non_upper_case_globals,
    reason = "exercise a caller-module constant with a generated binding name"
)]
const __model__reader: usize = 0;

#[test]
fn derive_preserves_caller_default_paths_and_const_names() -> Result<(), ModelError> {
    #[allow(
        non_snake_case,
        reason = "exercise an authored Option constructor name"
    )]
    const fn Some() -> u8 {
        17
    }
    #[allow(
        non_snake_case,
        reason = "exercise an authored Result constructor name"
    )]
    const fn Ok() -> bool {
        true
    }
    #[derive(Model)]
    #[model(crate = crate::renamed_runtime)]
    #[allow(
        non_upper_case_globals,
        reason = "exercise authored generated binding names"
    )]
    struct Port<const __model_reader: usize, const __model_member_1: usize>(
        #[model(default = Some)] u8,
        #[model(default = "Ok")] bool,
    );
    let input = [
        Event::Begin {
            kind: Compound::Tuple,
            members: ::core::option::Option::Some(0),
        },
        Event::End,
    ];
    let port =
        Port::<__model__reader, 1>::decode(&ModelPath::root(), &mut EventInput(input.into_iter()))?;
    assert_eq!(port.0, 17);
    assert!(port.1);
    ::core::result::Result::Ok(())
}

#[cfg(test)]
mod exact_lifetime {
    use super::{
        Decode, Describe, Description, Encode, Event, EventInput, Model, ModelError, ModelPath,
        ReadHint, ValueReader, ValueWriter, field, record, text,
    };

    struct Borrowed<'a>(&'a str);

    impl<'a> Decode<'a> for Borrowed<'a> {
        fn decode(
            path: &ModelPath<'_>,
            reader: &mut dyn ValueReader<'a>,
        ) -> Result<Self, ModelError> {
            <&str>::decode(path, reader).map(Self)
        }
    }

    struct Shorter<'read, 'de>(&'read mut dyn ValueReader<'de>);

    impl<'a, 'de: 'a> ValueReader<'a> for Shorter<'_, 'de> {
        fn read(
            &mut self,
            path: &ModelPath<'_>,
            hint: ReadHint,
        ) -> Result<Option<Event<'a>>, ModelError> {
            self.0.read(path, hint)
        }
    }

    fn describe() -> Description {
        <&str>::describe()
    }

    fn encode(
        value: &Borrowed<'_>,
        path: &ModelPath<'_>,
        writer: &mut dyn ValueWriter,
    ) -> Result<(), ModelError> {
        value.0.encode(path, writer)
    }

    fn decode<'a, 'de: 'a>(
        path: &ModelPath<'_>,
        reader: &mut dyn ValueReader<'de>,
    ) -> Result<Borrowed<'a>, ModelError> {
        Borrowed::decode(path, &mut Shorter(reader))
    }

    #[derive(Model)]
    #[model(crate = crate::renamed_runtime)]
    struct Holder<'a> {
        #[model(with = self)]
        value: Borrowed<'a>,
    }

    #[test]
    fn delegates_to_a_decoder_with_an_exact_input_lifetime() -> Result<(), ModelError> {
        let owned = String::from("borrowed through the custom decoder");
        let input = [record::<1>(), field("value"), text(&owned), Event::End];
        let holder = Holder::decode(&ModelPath::root(), &mut EventInput(input.into_iter()))?;
        assert!(std::ptr::eq(holder.value.0, owned.as_str()));
        Ok(())
    }
}

#[test]
fn projection_bounds_attach_to_mapped_fields_not_type_or_lifetime_markers() -> Result<(), ModelError>
{
    mod upstream {
        pub(crate) trait Source {
            type Item;
        }
        pub(crate) type Projected<T> = <T as Source>::Item;
    }
    struct Unmapped;
    impl upstream::Source for Unmapped {
        type Item = String;
    }
    #[derive(Model)]
    #[model(crate = crate::renamed_runtime)]
    #[allow(
        non_camel_case_types,
        reason = "exercise an authored runtime alias collision"
    )]
    struct Projected<'marker, __purrdf_model: upstream::Source> {
        value: upstream::Projected<__purrdf_model>,
        #[model(skip)]
        _marker: PhantomData<&'marker __purrdf_model>,
    }
    let short = String::from("borrowed source for an owned output");
    let input = [record::<1>(), field("value"), text(&short), Event::End];
    let decoded: Projected<'static, Unmapped> =
        Projected::decode(&ModelPath::root(), &mut EventInput(input.into_iter()))?;
    assert_eq!(decoded.value, short);
    Ok(())
}

#[test]
fn generated_names_do_not_shadow_the_model_or_its_field_type() -> Result<(), ModelError> {
    #[derive(Model)]
    #[model(crate = crate::renamed_runtime)]
    struct PurrdfRecordState(bool);
    #[derive(Model)]
    #[model(crate = crate::renamed_runtime)]
    #[allow(
        non_camel_case_types,
        reason = "exercise an authored runtime alias collision"
    )]
    struct __purrdf_model {
        state: PurrdfRecordState,
    }

    let input = [
        record::<1>(),
        field("state"),
        Event::Begin {
            kind: Compound::Newtype,
            members: Some(1),
        },
        Event::Scalar(Scalar::Bool(true)),
        Event::End,
        Event::End,
    ];
    let decoded = __purrdf_model::decode(&ModelPath::root(), &mut EventInput(input.into_iter()))?;
    assert!(decoded.state.0);
    Ok(())
}

#[cfg(test)]
mod recursive_declarations {
    use super::{Describe, Model, Shape};

    #[derive(Model)]
    #[model(crate = crate::renamed_runtime)]
    #[allow(
        unused_qualifications,
        reason = "exercise the qualified recursive form"
    )]
    struct Tree<T> {
        value: T,
        children: Vec<Self>,
        later: Vec<self::Tree<T>>,
    }

    #[test]
    fn recursive_paths_do_not_create_cyclic_mapping_bounds() {
        assert!(matches!(
            Tree::<u8>::describe().shape,
            Shape::Record([_, _, _])
        ));
    }
}

#[test]
fn recursive_field_and_self_predicate_keep_the_original_model_type() -> Result<(), ModelError> {
    trait Node {}
    #[derive(Model)]
    #[model(crate = crate::renamed_runtime)]
    struct Recursive
    where
        Self: Node,
    {
        children: Vec<Self>,
    }
    impl Node for Recursive {}

    let sequence = |members| Event::Begin {
        kind: Compound::Sequence,
        members: Some(members),
    };
    let input = [
        record::<1>(),
        field("children"),
        sequence(1),
        record::<1>(),
        field("children"),
        sequence(0),
        Event::End,
        Event::End,
        Event::End,
        Event::End,
    ];
    let tree = Recursive::decode(&ModelPath::root(), &mut EventInput(input.into_iter()))?;
    assert_eq!(tree.children.len(), 1);
    assert!(tree.children[0].children.is_empty());
    Ok(())
}

#[test]
fn untagged_record_selection_uses_read_aliases_and_requiredness() -> Result<(), ModelError> {
    #[derive(Debug, Model, PartialEq)]
    #[model(crate = crate::renamed_runtime, untagged)]
    enum Setting {
        Numeric {
            #[model(rename = "limit", alias = "cap", default)]
            value: u32,
        },
        Named {
            name: String,
        },
    }

    #[derive(Default)]
    struct Untagged<'de> {
        // The sample wire record carries zero or one unsigned field.
        wire_name: Option<&'de str>,
        started: bool,
        tail: std::collections::VecDeque<Event<'de>>,
    }

    impl<'de> ValueReader<'de> for Untagged<'de> {
        fn read(
            &mut self,
            path: &ModelPath<'_>,
            hint: ReadHint,
        ) -> Result<Option<Event<'de>>, ModelError> {
            if self.started {
                return Ok(self.tail.pop_front());
            }
            self.started = true;
            let ReadHint::Value(Shape::TaggedEnum {
                variants,
                tag: EnumTag::Untagged,
                ..
            }) = hint
            else {
                return Err(ModelError::mismatch(
                    path,
                    "described untagged alternatives",
                ));
            };
            let mut matches = variants.iter().filter(|variant| match variant.payload {
                VariantPayload::MappedRecord(
                    [
                        RecordMember::Field {
                            description,
                            aliases,
                            required,
                        },
                    ],
                ) => self.wire_name.map_or(!required, |wire| {
                    (wire == description.name || aliases.contains(&wire))
                        && matches!((description.value)().shape, Shape::Unsigned(_))
                }),
                VariantPayload::Record([description]) => self.wire_name.is_some_and(|wire| {
                    wire == description.name
                        && matches!((description.value)().shape, Shape::Unsigned(_))
                }),
                _ => false,
            });
            let selected = matches
                .next()
                .filter(|_| matches.next().is_none())
                .ok_or_else(|| ModelError::mismatch(path, "one matching untagged record"))?;
            if let Some(wire_name) = self.wire_name {
                self.tail.push_back(field(wire_name));
                self.tail.push_back(number(7));
            }
            self.tail.push_back(Event::End);
            Ok(Some(Event::Begin {
                kind: Compound::TaggedVariant {
                    name: Cow::Borrowed(selected.name),
                    ordinal: None,
                    shape: VariantShape::Record,
                    tag: EnumTag::Untagged,
                },
                members: Some(usize::from(self.wire_name.is_some())),
            }))
        }
    }

    let path = ModelPath::root();
    let mut aliased = Untagged {
        wire_name: Some("cap"),
        ..Untagged::default()
    };
    assert_eq!(
        Setting::decode(&path, &mut aliased)?,
        Setting::Numeric { value: 7 }
    );
    assert_eq!(
        Setting::decode(&path, &mut Untagged::default())?,
        Setting::Numeric { value: 0 }
    );
    let mut unknown = Untagged {
        wire_name: Some("other"),
        ..Untagged::default()
    };
    assert!(Setting::decode(&path, &mut unknown).is_err());
    Ok(())
}
