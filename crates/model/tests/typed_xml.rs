// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Application XML mappings preserve expanded names and ordered content.

use std::borrow::Cow;
use std::error::Error as _;

use purrdf_model::xml::{
    Attribute, Child, Content, Element, Item, Limits, MappingError, Name, Xml,
};
use purrdf_model::{
    Compound, Decode, Describe, Description, Encode, Event, InputLimits, ModelError, ModelPath,
    PathSegment, ReadHint, Shape, ValueReader, ValueWriter, VariantDescription, VariantPayload,
    VariantShape, decode, encode,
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

#[derive(Debug, PartialEq)]
enum Part {
    Text(String),
    Entry(String),
}

impl Describe for Part {
    fn describe() -> Description {
        const VARIANTS: &[VariantDescription] = &[
            VariantDescription {
                name: "Text",
                payload: VariantPayload::Newtype(String::describe),
            },
            VariantDescription {
                name: "Entry",
                payload: VariantPayload::Newtype(String::describe),
            },
        ];
        Description {
            name: Some("Part"),
            shape: Shape::Enum(VARIANTS),
        }
    }
}

impl Encode for Part {
    fn encode(&self, path: &ModelPath<'_>, writer: &mut dyn ValueWriter) -> Result<(), ModelError> {
        let (name, value) = match self {
            Self::Text(value) => ("Text", value),
            Self::Entry(value) => ("Entry", value),
        };
        writer.write(
            path,
            Event::Begin {
                kind: Compound::Variant {
                    name: name.into(),
                    ordinal: None,
                    shape: VariantShape::Newtype,
                },
                members: Some(1),
            },
        )?;
        value.encode(&path.index(0), writer)?;
        writer.write(path, Event::End)
    }
}

impl<'de> Decode<'de> for Part {
    fn decode(path: &ModelPath<'_>, reader: &mut dyn ValueReader<'de>) -> Result<Self, ModelError> {
        let Some(Event::Begin {
            kind:
                Compound::Variant {
                    name,
                    shape: VariantShape::Newtype,
                    ..
                },
            ..
        }) = reader.read(path, ReadHint::Value(Self::describe().shape))?
        else {
            return Err(ModelError::mismatch(path, "ordered XML variant"));
        };
        let value = String::decode(&path.index(0), reader)?;
        if reader.read(path, ReadHint::End)? != Some(Event::End) {
            return Err(ModelError::mismatch(path, "exactly one variant payload"));
        }
        match name.as_ref() {
            "Text" => Ok(Self::Text(value)),
            "Entry" => Ok(Self::Entry(value)),
            _ => Err(ModelError::mismatch(path, "text or entry variant")),
        }
    }
}

#[test]
fn namespace_prefixes_and_attribute_order_do_not_change_the_mixed_model() {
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
    let mut again = Vec::new();
    encode(&codec, &doc, &mut again).unwrap();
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
