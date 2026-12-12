// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Application XML mappings preserve expanded names and ordered content.

use std::borrow::Cow;
use std::error::Error as _;

use purrdf_hash::error::{ErrorValue, ErrorVisitor, StructuredError};
use purrdf_lex::xml::XML_NAMESPACE;
use purrdf_model::xml::{
    Attribute, Child, Content, Element, Item, Limits, MappingError, Name, Xml,
};
use purrdf_model::{
    Compound, Decode, Encode, Event, InputLimits, Model, ModelError, ModelPath, PathSegment,
    ReadHint, Scalar, Shape, ValueReader, ValueWriter, VariantShape, decode, encode,
};

const NS: &str = "https://example.org/document";
const ITEM: Element = Element::Scalar(Name {
    namespace: Some(NS),
    local: "item",
});
const ROOT_NAME: Name = Name {
    namespace: Some(NS),
    local: "doc",
};
const ATTRIBUTES: &[Attribute] = &[
    Attribute {
        field: "plain",
        name: Name {
            namespace: None,
            local: "id",
        },
    },
    Attribute {
        field: "qualified",
        name: Name {
            namespace: Some(NS),
            local: "id",
        },
    },
];
const ORDERED: Element = Element::Record {
    name: ROOT_NAME,
    attributes: ATTRIBUTES,
    content: Content::Ordered {
        field: "body",
        items: &[
            Item::Text { variant: "Text" },
            Item::Child {
                variant: "Entry",
                element: &ITEM,
            },
        ],
    },
};
const GROUPED: Element = Element::Record {
    name: ROOT_NAME,
    attributes: ATTRIBUTES,
    content: Content::Children(&[Child {
        field: "body",
        element: &ITEM,
        repeated: true,
    }]),
};
const TEXT: Element = Element::Record {
    name: ROOT_NAME,
    attributes: ATTRIBUTES,
    content: Content::Text { field: "body" },
};
const BYTES: InputLimits = InputLimits { max_bytes: 4_096 };
const MIXED: &str = r#"<doc xmlns="https://example.org/document" xmlns:a="https://example.org/document" id="🐈&#x9;&amp;" a:id="qualified">left<item>one</item>middle<item>two&#xD;</item>right</doc>"#;
const PREFIXED: &[u8] = br#"<p:doc xmlns:p="https://example.org/document" xmlns:z="https://example.org/document" z:id="qualified" id="&#x1F408;&#x9;&amp;">left<z:item>one</z:item>middle<p:item>two&#xD;</p:item>right</p:doc>"#;
const ONLY_CHILDREN: &[u8] = br#"<doc xmlns="https://example.org/document" xmlns:a="https://example.org/document" id="plain" a:id="qualified">
    <item>one</item><item>two</item>
</doc>"#;

#[derive(Debug, PartialEq)]
struct Document<T> {
    plain: String,
    qualified: String,
    body: T,
}

impl<T: Encode> Encode for Document<T> {
    fn encode(&self, path: &ModelPath<'_>, writer: &mut dyn ValueWriter) -> Result<(), ModelError> {
        writer.write(
            path,
            Event::Begin {
                kind: Compound::Record,
                members: Some(3),
            },
        )?;
        // Model order is independent of XML start-tag order.
        writer.write(path, Event::Field(Cow::Borrowed("body")))?;
        self.body.encode(&path.field("body"), writer)?;
        writer.write(path, Event::Field(Cow::Borrowed("qualified")))?;
        self.qualified.encode(&path.field("qualified"), writer)?;
        writer.write(path, Event::Field(Cow::Borrowed("plain")))?;
        self.plain.encode(&path.field("plain"), writer)?;
        writer.write(path, Event::End)
    }
}

impl<'de, T: Decode<'de>> Decode<'de> for Document<T> {
    fn decode(path: &ModelPath<'_>, reader: &mut dyn ValueReader<'de>) -> Result<Self, ModelError> {
        if !matches!(
            reader.read(path, ReadHint::Value(Shape::Record(&[])))?,
            Some(Event::Begin {
                kind: Compound::Record,
                ..
            })
        ) {
            return Err(ModelError::mismatch(path, "document record"));
        }
        let (mut plain, mut qualified, mut body) = (None, None, None);
        loop {
            match reader.read(path, ReadHint::Field)? {
                Some(Event::Field(field)) => match field.as_ref() {
                    "plain" => plain = Some(String::decode(&path.field("plain"), reader)?),
                    "qualified" => {
                        qualified = Some(String::decode(&path.field("qualified"), reader)?);
                    }
                    "body" => body = Some(T::decode(&path.field("body"), reader)?),
                    _ => return Err(ModelError::mismatch(&path.key(&field), "document field")),
                },
                Some(Event::End) => break,
                _ => return Err(ModelError::mismatch(path, "document field or end")),
            }
        }
        Ok(Self {
            plain: plain
                .ok_or_else(|| ModelError::mismatch(&path.field("plain"), "unqualified id"))?,
            qualified: qualified
                .ok_or_else(|| ModelError::mismatch(&path.field("qualified"), "namespaced id"))?,
            body: body
                .ok_or_else(|| ModelError::mismatch(&path.field("body"), "document content"))?,
        })
    }
}

#[derive(Debug, Model, PartialEq)]
enum Part {
    Text(String),
    Entry(String),
}

#[test]
fn namespace_prefixes_and_attribute_order_do_not_change_the_mixed_model() {
    #[derive(Model)]
    struct DerivedDocument {
        plain: String,
        qualified: String,
        body: Vec<Part>,
    }

    let codec = Xml::new(&ORDERED, Limits::default());
    let doc = decode::<Document<Vec<Part>>>(&codec, MIXED.as_bytes(), BYTES).unwrap();
    assert_eq!(
        decode::<Document<Vec<Part>>>(&codec, PREFIXED, BYTES).unwrap(),
        doc
    );
    assert_eq!(doc.plain, "🐈\t&");
    assert_eq!(doc.qualified, "qualified");
    assert_eq!(
        doc.body,
        [
            Part::Text("left".into()),
            Part::Entry("one".into()),
            Part::Text("middle".into()),
            Part::Entry("two\r".into()),
            Part::Text("right".into()),
        ]
    );

    let mut output = Vec::new();
    encode(&codec, &doc, &mut output).unwrap();
    let native = purrdf_lex::xml::Document::parse(std::str::from_utf8(&output).unwrap()).unwrap();
    let root = native.root_element();
    assert_eq!(root.tag_name().namespace(), Some(NS));
    assert_eq!(root.attribute("id"), Some("🐈\t&"));
    assert_eq!(root.attribute((NS, "id")), Some("qualified"));
    assert_eq!(
        root.children()
            .filter(purrdf_lex::xml::Node::is_element)
            .count(),
        2
    );
    assert_eq!(
        decode::<Document<Vec<Part>>>(&codec, &output, BYTES).unwrap(),
        doc
    );
    let derived: DerivedDocument = decode(&codec, PREFIXED, BYTES).unwrap();
    let mut again = Vec::new();
    encode(&codec, &derived, &mut again).unwrap();
    assert_eq!(again, output);
}

#[test]
fn grouped_children_refuse_the_first_text_run_that_ordered_content_retains() {
    let grouped = Xml::new(&GROUPED, Limits::default());
    let ordered = Xml::new(&ORDERED, Limits::default());
    let error = decode::<Document<Vec<String>>>(&grouped, MIXED.as_bytes(), BYTES).unwrap_err();
    let cause = error
        .source()
        .unwrap()
        .downcast_ref::<MappingError>()
        .unwrap();
    assert_eq!(cause.byte_offset, MIXED.find("left").unwrap());
    assert!(cause.reason.contains("ordered-content"));
    assert!(decode::<Document<Vec<Part>>>(&ordered, MIXED.as_bytes(), BYTES).is_ok());

    let little_endian: Vec<u8> = std::iter::once(0xfeff_u16)
        .chain(MIXED.encode_utf16())
        .flat_map(u16::to_le_bytes)
        .collect();
    let error = decode::<Document<Vec<String>>>(&grouped, &little_endian, BYTES).unwrap_err();
    let offset = error
        .source()
        .unwrap()
        .downcast_ref::<MappingError>()
        .unwrap()
        .byte_offset;
    assert_eq!(
        offset,
        2 + 2 * MIXED[..MIXED.find("left").unwrap()].encode_utf16().count()
    );
    assert!(decode::<Document<Vec<Part>>>(&ordered, &little_endian, BYTES).is_ok());

    let children = decode::<Document<Vec<String>>>(&grouped, ONLY_CHILDREN, BYTES).unwrap();
    assert_eq!(children.body, ["one", "two"]);
    let mut fresh = Vec::new();
    encode(&grouped, &children, &mut fresh).unwrap();
    assert_eq!(
        decode::<Document<Vec<String>>>(&grouped, &fresh, BYTES).unwrap(),
        children
    );
}

#[test]
fn ordered_text_members_that_xml_would_merge_are_not_silently_collapsed() {
    let codec = Xml::new(&ORDERED, Limits::default());
    let mut doc = Document {
        plain: String::new(),
        qualified: String::new(),
        body: vec![Part::Text("a".into()), Part::Text("b".into())],
    };
    let mut output = Vec::new();
    let error = encode(&codec, &doc, &mut output).unwrap_err();
    assert_eq!(
        error.path().unwrap(),
        [PathSegment::Field("body"), PathSegment::Index(1)]
    );
    doc.body.insert(1, Part::Entry(String::new()));
    assert_eq!(output, b"");
    encode(&codec, &doc, &mut output).unwrap();
    assert_eq!(
        decode::<Document<Vec<Part>>>(&codec, &output, BYTES).unwrap(),
        doc
    );
}

#[test]
fn physical_element_depth_and_staged_model_storage_are_independent_bounds() {
    let shallow = Xml::new(
        &GROUPED,
        Limits {
            max_depth: 1,
            ..Limits::default()
        },
    );
    assert!(decode::<Document<Vec<String>>>(&shallow, ONLY_CHILDREN, BYTES).is_err());
    let with_children = Xml::new(
        &GROUPED,
        Limits {
            max_depth: 2,
            ..Limits::default()
        },
    );
    let doc = decode::<Document<Vec<String>>>(&with_children, ONLY_CHILDREN, BYTES).unwrap();
    let mut output = Vec::new();
    assert!(encode(&shallow, &doc, &mut output).is_err());
    output.clear();
    encode(&with_children, &doc, &mut output).unwrap();

    let smallest = Xml::new(
        &GROUPED,
        Limits {
            max_depth: 2,
            max_model_bytes: 0,
        },
    );
    let refused = decode::<Document<Vec<String>>>(&smallest, &output, BYTES).unwrap_err();
    assert!(matches!(
        refused.kind(),
        purrdf_model::ModelErrorKind::Storage(_)
    ));
    assert_eq!(
        decode::<Document<Vec<String>>>(&with_children, &output, BYTES).unwrap(),
        doc
    );
    let mut refused = Vec::new();
    let error = encode(&smallest, &doc, &mut refused).unwrap_err();
    assert!(matches!(
        error.kind(),
        purrdf_model::ModelErrorKind::Storage(_)
    ));
    assert_eq!(refused, b"");
}

#[test]
fn element_text_field_does_not_consume_child_elements_as_text() {
    let codec = Xml::new(&TEXT, Limits::default());
    let refused = decode::<Document<String>>(&codec, ONLY_CHILDREN, BYTES).unwrap_err();
    let cause = refused
        .source()
        .unwrap()
        .downcast_ref::<MappingError>()
        .unwrap();
    assert_eq!(
        cause.byte_offset,
        ONLY_CHILDREN
            .windows(6)
            .position(|bytes| bytes == b"<item>")
            .unwrap()
    );

    let input = br#"<doc xmlns="https://example.org/document" xmlns:a="https://example.org/document" id="plain" a:id="qualified">cat &amp; dog<![CDATA[ <3]]></doc>"#;
    let doc = decode::<Document<String>>(&codec, input, BYTES).unwrap();
    assert_eq!(doc.body, "cat & dog <3");
    let mut fresh = Vec::new();
    encode(&codec, &doc, &mut fresh).unwrap();
    assert_eq!(
        decode::<Document<String>>(&codec, &fresh, BYTES).unwrap(),
        doc
    );
}

// Typed error inspection: every fact is read from the structured error, never
// from rendered text.
struct Facts(Vec<String>);

impl<'error> ErrorVisitor<'error> for Facts {
    fn variant(&mut self, code: &'static str) {
        self.0.push(code.to_owned());
    }

    fn value(&mut self, name: Option<&'static str>, value: ErrorValue<'error>) {
        let name = name.unwrap_or("");
        match value {
            ErrorValue::Code(text) | ErrorValue::Text(text) => {
                self.0.push(format!("{name}={text}"));
            }
            ErrorValue::ByteCount(count) => self.0.push(format!("{name}={count}")),
            ErrorValue::Character(value) => self.0.push(format!("{name}={value}")),
            ErrorValue::Cause(cause) => cause.visit(self),
            _ => {}
        }
    }

    fn begin_list(&mut self, _: Option<&'static str>, _: usize) {}

    fn end_list(&mut self) {}

    fn begin_record(&mut self, _: Option<&'static str>, code: &'static str) {
        self.0.push(code.to_owned());
    }

    fn end_record(&mut self) {}
}

/// The leading facts of an error; a located error also reports its model path.
fn leading(error: &ModelError, count: usize) -> Vec<String> {
    let mut facts = facts(error);
    facts.truncate(count);
    facts
}

fn facts(error: &ModelError) -> Vec<String> {
    let mut facts = Facts(Vec::new());
    error.visit(&mut facts);
    facts.0
}

/// The byte offset and rule of a refused mapping, after proving that the
/// error is the typed mapping refusal and not another kind.
fn mapping(error: &ModelError) -> (usize, String) {
    let facts = facts(error);
    assert_eq!(facts[0], "model.malformed", "{facts:?}");
    assert!(
        facts.iter().any(|fact| fact == "xml-model-mapping"),
        "{facts:?}"
    );
    let find = |key: &str| {
        facts
            .iter()
            .find_map(|fact| fact.strip_prefix(key))
            .unwrap_or_else(|| panic!("no {key} in {facts:?}"))
            .to_owned()
    };
    (find("byte_offset=").parse().unwrap(), find("reason="))
}

fn refusal<T: for<'de> Decode<'de>>(codec: &Xml, input: &str) -> (usize, String) {
    mapping(
        &decode::<T>(codec, input.as_bytes(), BYTES)
            .err()
            .unwrap_or_else(|| panic!("the input was accepted: {input}")),
    )
}

fn start(attributes: &str) -> String {
    format!(r#"<doc xmlns="{NS}" xmlns:a="{NS}" id="p" a:id="q"{attributes}>"#)
}

const PLAIN_ID: Attribute = Attribute {
    field: "plain",
    name: Name {
        namespace: None,
        local: "id",
    },
};
const ORDER_ITEMS: &[Item] = &[
    Item::Text { variant: "Text" },
    Item::Child {
        variant: "Entry",
        element: &ITEM,
    },
];
const LANG: Element = Element::Record {
    name: ROOT_NAME,
    attributes: &[
        PLAIN_ID,
        Attribute {
            field: "qualified",
            name: Name {
                namespace: Some(XML_NAMESPACE),
                local: "lang",
            },
        },
    ],
    content: Content::Ordered {
        field: "body",
        items: ORDER_ITEMS,
    },
};
const SECOND: Element = Element::Scalar(Name {
    namespace: Some(NS),
    local: "second",
});
const TWO: Element = Element::Record {
    name: ROOT_NAME,
    attributes: &[PLAIN_ID],
    content: Content::Children(&[
        Child {
            field: "qualified",
            element: &SECOND,
            repeated: false,
        },
        Child {
            field: "body",
            element: &ITEM,
            repeated: false,
        },
    ]),
};
const ENTRIES_ONLY: Element = Element::Record {
    name: ROOT_NAME,
    attributes: ATTRIBUTES,
    content: Content::Ordered {
        field: "body",
        items: &[Item::Child {
            variant: "Entry",
            element: &ITEM,
        }],
    },
};
const TEXT_ONLY: Element = Element::Record {
    name: ROOT_NAME,
    attributes: ATTRIBUTES,
    content: Content::Ordered {
        field: "body",
        items: &[Item::Text { variant: "Text" }],
    },
};
const SLIM: Element = Element::Record {
    name: ROOT_NAME,
    attributes: &[PLAIN_ID],
    content: Content::Text { field: "body" },
};

#[test]
fn root_element_with_another_expanded_name_is_refused() {
    let codec = Xml::new(&ORDERED, Limits::default());
    assert!(decode::<Document<Vec<Part>>>(&codec, MIXED.as_bytes(), BYTES).is_ok());
    let other_namespace = MIXED.replacen(NS, "https://example.org/other", 1);
    let other_local = MIXED.replace("<doc", "<root").replace("</doc", "</root");
    for input in [other_namespace, other_local] {
        assert_eq!(
            refusal::<Document<Vec<Part>>>(&codec, &input),
            (0, "unexpected expanded element name".to_owned())
        );
    }
}

#[test]
fn child_element_in_another_namespace_is_not_the_mapped_child() {
    let wrong = MIXED.replace(
        "<item>one",
        r#"<item xmlns="https://example.org/other">one"#,
    );
    let at = wrong.find("<item xmlns").unwrap();
    let ordered = Xml::new(&ORDERED, Limits::default());
    assert_eq!(
        refusal::<Document<Vec<Part>>>(&ordered, &wrong),
        (
            at,
            "child element has no ordered-content variant".to_owned()
        )
    );
    let grouped = Xml::new(&GROUPED, Limits::default());
    let wrong = format!(
        "{}<item xmlns=\"https://example.org/other\">x</item></doc>",
        start("")
    );
    assert_eq!(
        refusal::<Document<Vec<String>>>(&grouped, &wrong),
        (
            wrong.find("<item xmlns").unwrap(),
            "unmapped, repeated or out-of-order child element".to_owned()
        )
    );
    let right = format!("{}<item>x</item></doc>", start(""));
    assert!(decode::<Document<Vec<String>>>(&grouped, right.as_bytes(), BYTES).is_ok());
}

#[test]
fn attributes_without_a_model_field_are_refused_until_the_layout_maps_them() {
    let ordered = Xml::new(&ORDERED, Limits::default());
    for (attribute, name) in [
        (r#" xml:lang="en""#, "xml:lang"),
        (r#" xml:space="preserve""#, "xml:space"),
        (
            r#" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:schemaLocation="x y""#,
            "xsi:schemaLocation",
        ),
        (r#" other="1""#, "other="),
    ] {
        let input = format!("{}left</doc>", start(attribute));
        assert_eq!(
            refusal::<Document<Vec<Part>>>(&ordered, &input),
            (
                input.rfind(name).unwrap(),
                "an attribute has no model field".to_owned()
            ),
            "{attribute}"
        );
    }
    assert!(
        decode::<Document<Vec<Part>>>(
            &ordered,
            format!("{}left</doc>", start("")).as_bytes(),
            BYTES
        )
        .is_ok()
    );

    // The same attribute is data under a layout that maps the XML namespace.
    let lang = Xml::new(&LANG, Limits::default());
    let input = format!(r#"<doc xmlns="{NS}" id="p" xml:lang="en">left<item>one</item></doc>"#);
    let doc = decode::<Document<Vec<Part>>>(&lang, input.as_bytes(), BYTES).unwrap();
    assert_eq!((doc.plain.as_str(), doc.qualified.as_str()), ("p", "en"));
    let mut output = Vec::new();
    encode(&lang, &doc, &mut output).unwrap();
    let native = purrdf_lex::xml::Document::parse(std::str::from_utf8(&output).unwrap()).unwrap();
    assert_eq!(
        native.root_element().attribute((XML_NAMESPACE, "lang")),
        Some("en")
    );
    assert!(
        std::str::from_utf8(&output)
            .unwrap()
            .contains(" xml:lang=\"en\"")
    );
    assert_eq!(
        decode::<Document<Vec<Part>>>(&lang, &output, BYTES).unwrap(),
        doc
    );
}

#[test]
fn scalar_elements_take_no_attributes() {
    let grouped = Xml::new(&GROUPED, Limits::default());
    let input = format!(r#"{}<item id="x">one</item></doc>"#, start(""));
    assert_eq!(
        refusal::<Document<Vec<String>>>(&grouped, &input),
        (
            input.find("id=\"x\"").unwrap(),
            "an attribute has no model field".to_owned()
        )
    );
    let input = format!("{}<item>one</item></doc>", start(""));
    assert!(decode::<Document<Vec<String>>>(&grouped, input.as_bytes(), BYTES).is_ok());
}

#[test]
fn grouped_children_must_be_mapped_once_and_in_layout_order() {
    let codec = Xml::new(&TWO, Limits::default());
    let open = format!(r#"<doc xmlns="{NS}" id="p">"#);
    let ok = format!("{open}<second>q</second><item>b</item></doc>");
    let doc = decode::<Document<String>>(&codec, ok.as_bytes(), BYTES).unwrap();
    assert_eq!((doc.qualified.as_str(), doc.body.as_str()), ("q", "b"));

    let rejected = [
        (
            format!("{open}<item>b</item><second>q</second></doc>"),
            "<second>",
        ),
        (
            format!("{open}<second>q</second><item>b</item><item>c</item></doc>"),
            "<item>c",
        ),
        (
            format!("{open}<second>q</second><item>b</item><other/></doc>"),
            "<other/>",
        ),
    ];
    for (input, needle) in rejected {
        assert_eq!(
            refusal::<Document<String>>(&codec, &input),
            (
                input.find(needle).unwrap(),
                "unmapped, repeated or out-of-order child element".to_owned()
            ),
            "{input}"
        );
    }
}

#[test]
fn ordered_content_needs_a_variant_for_each_child_and_text_run() {
    let entries = Xml::new(&ENTRIES_ONLY, Limits::default());
    let no_text = format!("{}<item>one</item></doc>", start(""));
    assert_eq!(
        decode::<Document<Vec<Part>>>(&entries, no_text.as_bytes(), BYTES)
            .unwrap()
            .body,
        [Part::Entry("one".into())]
    );
    let text = format!("{}left<item>one</item></doc>", start(""));
    assert_eq!(
        refusal::<Document<Vec<Part>>>(&entries, &text),
        (
            text.find("left").unwrap(),
            "character data has no ordered-content variant".to_owned()
        )
    );

    let texts = Xml::new(&TEXT_ONLY, Limits::default());
    let only_text = format!("{}left</doc>", start(""));
    assert_eq!(
        decode::<Document<Vec<Part>>>(&texts, only_text.as_bytes(), BYTES)
            .unwrap()
            .body,
        [Part::Text("left".into())]
    );
    let child = format!("{}left<item>one</item></doc>", start(""));
    assert_eq!(
        refusal::<Document<Vec<Part>>>(&texts, &child),
        (
            child.find("<item>").unwrap(),
            "child element has no ordered-content variant".to_owned()
        )
    );
    let ordered = Xml::new(&ORDERED, Limits::default());
    let unknown = format!("{}left<other>one</other></doc>", start(""));
    assert_eq!(
        refusal::<Document<Vec<Part>>>(&ordered, &unknown),
        (
            unknown.find("<other>").unwrap(),
            "child element has no ordered-content variant".to_owned()
        )
    );
}

fn lexical<T: for<'de> Decode<'de> + PartialEq + std::fmt::Debug>(
    valid: &str,
    expected: &T,
    invalid: &str,
    reason: &str,
) {
    let codec = Xml::new(&TEXT, Limits::default());
    let ok = format!("{}{valid}</doc>", start(""));
    let doc = decode::<Document<T>>(&codec, ok.as_bytes(), BYTES).unwrap();
    assert_eq!(&doc.body, expected);
    let bad = format!("{}{invalid}</doc>", start(""));
    assert_eq!(
        refusal::<Document<T>>(&codec, &bad),
        (
            bad.len() - invalid.len() - "</doc>".len(),
            reason.to_owned()
        )
    );
}

#[test]
fn element_text_must_be_the_lexical_form_of_the_model_scalar() {
    lexical("true", &true, "yes", "expected true or false");
    lexical("-5", &-5_i64, "1.5", "expected a signed integer");
    lexical("5", &5_u32, "-5", "expected a nonnegative integer");
    lexical("1.5", &1.5_f64, "abc", "expected a floating-point value");
    lexical("1.5", &1.5_f32, "abc", "expected a floating-point value");
    lexical("a", &'a', "ab", "expected one Unicode scalar");
    lexical("", &(), "x", "expected empty element text");
}

// Emits a fixed event run in place of one model value.
struct Raw(fn(&ModelPath<'_>, &mut dyn ValueWriter) -> Result<(), ModelError>);

impl Encode for Raw {
    fn encode(&self, path: &ModelPath<'_>, writer: &mut dyn ValueWriter) -> Result<(), ModelError> {
        (self.0)(path, writer)
    }
}

fn written<T: Encode>(codec: &Xml, value: &Document<T>) -> (Result<(), ModelError>, Vec<u8>) {
    let mut output = Vec::new();
    let result = encode(codec, value, &mut output);
    (result, output)
}

fn document<T>(body: T) -> Document<T> {
    Document {
        plain: "p".into(),
        qualified: "q".into(),
        body,
    }
}

#[test]
fn writer_refuses_an_empty_text_run_and_writes_nothing() {
    let codec = Xml::new(&ORDERED, Limits::default());
    let (result, output) = written(&codec, &document(vec![Part::Text(String::new())]));
    assert_eq!(
        leading(&result.unwrap_err(), 2),
        [
            "model.mismatch",
            "expected=one nonempty XML text run between elements"
        ]
    );
    assert_eq!(output, b"");
    let doc = document(vec![Part::Text("a".into())]);
    let (result, output) = written(&codec, &doc);
    result.unwrap();
    assert_eq!(
        decode::<Document<Vec<Part>>>(&codec, &output, BYTES).unwrap(),
        doc
    );
}

#[test]
fn writer_refuses_characters_xml_cannot_spell_before_writing_their_value() {
    let codec = Xml::new(&ORDERED, Limits::default());
    // Each value starts with ordinary text that must not reach the sink.
    for (plain, text, offset, character) in [
        ("zq\u{1}", "ok", 2, '\u{1}'),
        ("ok", "zq\u{1}", 2, '\u{1}'),
        ("zq\u{FFFE}", "ok", 2, '\u{FFFE}'),
        ("ok", "zq\u{FFFF}", 2, '\u{FFFF}'),
    ] {
        let doc = Document {
            plain: plain.into(),
            qualified: "q".into(),
            body: vec![Part::Text(text.into())],
        };
        let (result, output) = written(&codec, &doc);
        assert_eq!(
            leading(&result.unwrap_err(), 5),
            [
                "model.malformed".to_owned(),
                "expected=an XML character value".to_owned(),
                "xml-invalid-character".to_owned(),
                format!("byte_offset={offset}"),
                format!("character={character}"),
            ]
        );
        assert!(
            !output.windows(2).any(|pair| pair == b"zq"),
            "{plain:?} {text:?}"
        );
    }
    let doc = Document {
        plain: "\t\n\r\u{D7FF}\u{FFFD}\u{10000}".into(),
        qualified: "q".into(),
        body: vec![Part::Text("\t\n\r\u{E000}".into())],
    };
    let (result, output) = written(&codec, &doc);
    result.unwrap();
    assert_eq!(
        decode::<Document<Vec<Part>>>(&codec, &output, BYTES).unwrap(),
        doc
    );
}

#[test]
fn writer_refuses_a_model_field_the_layout_does_not_place() {
    #[derive(Debug, Model, PartialEq)]
    struct Slim {
        plain: String,
        body: String,
    }

    let codec = Xml::new(&SLIM, Limits::default());
    let (result, output) = written(&codec, &document(String::from("b")));
    assert_eq!(
        leading(&result.unwrap_err(), 2),
        [
            "model.mismatch",
            "expected=XML layout entries for all model fields"
        ]
    );
    assert_eq!(output, b"");
    let slim = Slim {
        plain: "p".into(),
        body: "b".into(),
    };
    let mut output = Vec::new();
    encode(&codec, &slim, &mut output).unwrap();
    assert_eq!(decode::<Slim>(&codec, &output, BYTES).unwrap(), slim);
}

fn variant<'a>(shape: VariantShape) -> Compound<'a> {
    Compound::Variant {
        name: Cow::Borrowed("Entry"),
        ordinal: None,
        shape,
    }
}

fn entry(
    shape: VariantShape,
    path: &ModelPath<'_>,
    writer: &mut dyn ValueWriter,
) -> Result<(), ModelError> {
    writer.write(
        path,
        Event::Begin {
            kind: Compound::Sequence,
            members: None,
        },
    )?;
    writer.write(
        path,
        Event::Begin {
            kind: variant(shape),
            members: None,
        },
    )?;
    if shape == VariantShape::Newtype {
        writer.write(path, Event::Scalar(Scalar::Text(Cow::Borrowed("x"))))?;
    }
    writer.write(path, Event::End)?;
    writer.write(path, Event::End)
}

#[test]
fn writer_refuses_enum_shapes_maps_and_bytes_that_xml_cannot_hold() {
    let ordered = Xml::new(&ORDERED, Limits::default());
    let (result, output) = written(
        &ordered,
        &document(Raw(|path, writer| {
            entry(VariantShape::Newtype, path, writer)
        })),
    );
    result.unwrap();
    assert!(output.starts_with(b"<e:doc"));

    let wrapper = [
        "model.mismatch",
        "expected=record, sequence or a one-value XML wrapper",
    ];
    let unit = Raw(|path, writer| entry(VariantShape::Unit, path, writer));
    let tuple = Raw(|path, writer| entry(VariantShape::Tuple, path, writer));
    let record = Raw(|path, writer| entry(VariantShape::Record, path, writer));
    let map = Raw(|path, writer| {
        writer.write(
            path,
            Event::Begin {
                kind: Compound::Map,
                members: None,
            },
        )
    });
    for body in [unit, tuple, record, map] {
        let (result, output) = written(&ordered, &document(body));
        assert_eq!(leading(&result.unwrap_err(), 2), wrapper);
        assert_eq!(output, b"");
    }

    let text = Xml::new(&TEXT, Limits::default());
    let (result, output) = written(
        &text,
        &document(Raw(|path, writer| {
            writer.write(path, Event::Scalar(Scalar::Text(Cow::Borrowed("x"))))
        })),
    );
    result.unwrap();
    assert!(output.starts_with(b"<e:doc"));
    let (result, output) = written(
        &text,
        &document(Raw(|path, writer| {
            writer.write(path, Event::Scalar(Scalar::Bytes(Cow::Borrowed(b"x"))))
        })),
    );
    assert_eq!(
        leading(&result.unwrap_err(), 2),
        ["model.mismatch", "expected=an XML lexical scalar"]
    );
    assert_eq!(output, b"");
}
