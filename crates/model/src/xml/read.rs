// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::borrow::Cow;
use std::fmt;

use purrdf_hash::error::{ErrorValue, ErrorVisitor, NativeError, StructuredError};
use purrdf_lex::terminals::is_ws;
use purrdf_lex::xml::{self, Document, Node, Options};

use super::{Account, Child, Content, Element, Item, MappingError, Name, Segment, Xml, locate};
use crate::{
    Compound, Event, ModelError, ModelPath, ReadHint, Scalar, Shape, ValueReader, VariantShape,
};

#[derive(Clone, Copy)]
enum Encoding {
    Utf8,
    Utf16,
    Latin1,
}

struct Source<'de> {
    text: Cow<'de, str>,
    encoding: Encoding,
}

impl<'de> Source<'de> {
    fn read(input: &'de [u8]) -> Result<Self, ModelError> {
        let text = xml::decode(input).map_err(|cause| {
            ModelError::malformed(&ModelPath::root(), "XML document encoding", cause)
        })?;
        let encoding = match (&text, input) {
            (Cow::Borrowed(_), _) => Encoding::Utf8,
            (
                _,
                [0xfe, 0xff, ..]
                | [0xff, 0xfe, ..]
                | [0, b'<', 0, b'?', ..]
                | [b'<', 0, b'?', 0, ..],
            ) => Encoding::Utf16,
            _ => Encoding::Latin1,
        };
        Ok(Self { text, encoding })
    }

    fn mapping(
        &self,
        path: &ModelPath<'_>,
        offset: usize,
        reason: &'static str,
    ) -> Result<MappingError, ModelError> {
        // Native node and attribute offsets are UTF-8 boundaries in the text
        // the shared decoder supplied. A BOM is retained in either encoding.
        // An offset off a boundary is a broken invariant, never a position.
        let Some(preceding) = self.text.get(..offset) else {
            return Err(ModelError::mismatch(
                path,
                "an XML offset on a character boundary",
            ));
        };
        let byte_offset = match self.encoding {
            Encoding::Utf8 => offset,
            Encoding::Utf16 => preceding.encode_utf16().count() * 2,
            Encoding::Latin1 => preceding.chars().count(),
        };
        Ok(MappingError {
            byte_offset,
            reason,
        })
    }

    fn refusal(&self, path: &ModelPath<'_>, offset: usize, reason: &'static str) -> ModelError {
        match self.mapping(path, offset, reason) {
            Ok(at) => ModelError::malformed(path, "XML model mapping", at),
            Err(error) => error,
        }
    }

    /// A refusal of an integer outside its requested width.
    fn ranged(
        &self,
        path: &ModelPath<'_>,
        offset: usize,
        reason: &'static str,
        (value, bits, cause): (Spelled, u32, std::num::TryFromIntError),
    ) -> ModelError {
        match self.mapping(path, offset, reason) {
            Ok(at) => ModelError::malformed(
                path,
                "XML model mapping",
                RangeRefusal {
                    at,
                    value,
                    bits,
                    cause,
                },
            ),
            Err(error) => error,
        }
    }

    /// A refusal that keeps the native conversion error that caused it.
    fn caused<C: NativeError + 'static>(
        &self,
        path: &ModelPath<'_>,
        offset: usize,
        reason: &'static str,
        cause: C,
    ) -> ModelError {
        match self.mapping(path, offset, reason) {
            Ok(at) => ModelError::malformed(path, "XML model mapping", ScalarRefusal { at, cause }),
            Err(error) => error,
        }
    }
}

/// A located mapping refusal whose native parse or range error is its source.
#[derive(Debug)]
struct ScalarRefusal<C> {
    at: MappingError,
    cause: C,
}

impl<C: std::error::Error + 'static> fmt::Display for ScalarRefusal<C> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "{}: {}", self.at, self.cause)
    }
}

impl<C: std::error::Error + 'static> std::error::Error for ScalarRefusal<C> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.cause)
    }
}

impl<C: StructuredError> StructuredError for ScalarRefusal<C> {
    fn visit<'error>(&'error self, visitor: &mut dyn ErrorVisitor<'error>) {
        visitor.variant("xml-model-scalar");
        visitor.value(
            Some("byte_offset"),
            ErrorValue::ByteCount(self.at.byte_offset as u128),
        );
        visitor.value(Some("reason"), ErrorValue::Text(self.at.reason));
        visitor.value(Some("cause"), ErrorValue::Cause(&self.cause));
    }
}

/// The integer an XML scalar spelled, before any width was applied.
#[derive(Clone, Copy, Debug)]
enum Spelled {
    Signed(i128),
    Unsigned(u128),
}

/// A located refusal of an integer that the requested width cannot hold. It
/// keeps the rejected value, the width in bits and the native range error.
#[derive(Debug)]
struct RangeRefusal {
    at: MappingError,
    value: Spelled,
    bits: u32,
    cause: std::num::TryFromIntError,
}

impl fmt::Display for RangeRefusal {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.value {
            Spelled::Signed(value) => write!(out, "{}: {value}", self.at),
            Spelled::Unsigned(value) => write!(out, "{}: {value}", self.at),
        }?;
        write!(out, " does not fit {} bits: {}", self.bits, self.cause)
    }
}

impl std::error::Error for RangeRefusal {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.cause)
    }
}

impl StructuredError for RangeRefusal {
    fn visit<'error>(&'error self, visitor: &mut dyn ErrorVisitor<'error>) {
        visitor.variant("xml-model-integer-width");
        visitor.value(
            Some("byte_offset"),
            ErrorValue::ByteCount(self.at.byte_offset as u128),
        );
        visitor.value(Some("reason"), ErrorValue::Text(self.at.reason));
        visitor.value(
            Some("value"),
            match self.value {
                Spelled::Signed(value) => ErrorValue::Signed(value),
                Spelled::Unsigned(value) => ErrorValue::Unsigned(value),
            },
        );
        visitor.value(Some("bits"), ErrorValue::Unsigned(u128::from(self.bits)));
        visitor.value(Some("cause"), ErrorValue::Cause(&self.cause));
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Record,
    Sequence,
    Variant(&'static str),
}

enum Token<'de> {
    Begin { kind: Kind, after: usize },
    End,
    Field(&'static str),
    Text(Cow<'de, str>, usize),
}

/// The model event reader opened by [`Xml`].
pub struct Reader<'de> {
    source: Source<'de>,
    events: std::iter::Peekable<std::vec::IntoIter<Token<'de>>>,
    at: usize,
    wrapped_until: Vec<usize>,
    account: Account,
}

impl fmt::Debug for Reader<'_> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("Reader")
            .field("event_index", &self.at)
            .finish_non_exhaustive()
    }
}

impl<'de> Reader<'de> {
    pub(super) fn open(codec: Xml, input: &'de [u8]) -> Result<Self, ModelError> {
        let source = Source::read(input)?;
        let native = Document::parse_with_options(
            &source.text,
            Options {
                max_depth: codec.limits.max_depth,
                ..Options::default()
            },
        )
        .map_err(|cause| {
            ModelError::malformed(&ModelPath::root(), "well-formed XML document", cause)
        })?;
        let mut project = Projector::new(&source, codec);
        project.walk(native.root_element(), codec.root)?;
        let Projector {
            tokens,
            tasks,
            open,
            at,
            mut account,
            ..
        } = project;
        account.admit(&ModelPath::root(), |memory| {
            memory.release_vec(tasks)?;
            memory.release_vec(open)?;
            memory.release_vec(at)
        })?;
        Ok(Self {
            source,
            events: tokens.into_iter().peekable(),
            at: 0,
            wrapped_until: Vec::new(),
            account,
        })
    }

    fn wrapper(
        &mut self,
        path: &ModelPath<'_>,
        hint: ReadHint,
    ) -> Result<Option<Event<'de>>, ModelError> {
        let Some(after) = self.events.peek().and_then(|event| match event {
            Token::Begin { after, .. } => Some(*after),
            Token::Text(..) => Some(self.at + 1),
            _ => None,
        }) else {
            return Ok(None);
        };
        let kind = match hint {
            ReadHint::Value(Shape::Option(_)) => Compound::Some,
            ReadHint::Value(Shape::Newtype(_) | Shape::MappedNewtype(_)) => Compound::Newtype,
            _ => return Ok(None),
        };
        self.account
            .admit(path, |memory| memory.push(&mut self.wrapped_until, after))?;
        Ok(Some(Event::Begin {
            kind,
            members: Some(1),
        }))
    }

    fn scalar(
        &self,
        path: &ModelPath<'_>,
        hint: ReadHint,
        text: Cow<'de, str>,
        offset: usize,
    ) -> Result<Scalar<'de>, ModelError> {
        let refusal = |reason| self.source.refusal(path, offset, reason);
        match hint {
            ReadHint::Value(Shape::Bool) => text.parse().map(Scalar::Bool).map_err(|cause| {
                self.source
                    .caused(path, offset, "expected true or false", cause)
            }),
            ReadHint::Value(Shape::Signed(bits)) => {
                let value = text.parse::<i128>().map_err(|cause| {
                    self.source
                        .caused(path, offset, "expected a signed integer", cause)
                })?;
                fits_signed(bits, value).map_err(|cause| {
                    self.source.ranged(
                        path,
                        offset,
                        "signed integer outside the requested width",
                        (Spelled::Signed(value), bits, cause),
                    )
                })?;
                Ok(Scalar::Signed(value))
            }
            ReadHint::Value(Shape::Unsigned(bits)) => {
                let value = text.parse::<u128>().map_err(|cause| {
                    self.source
                        .caused(path, offset, "expected a nonnegative integer", cause)
                })?;
                fits_unsigned(bits, value).map_err(|cause| {
                    self.source.ranged(
                        path,
                        offset,
                        "nonnegative integer outside the requested width",
                        (Spelled::Unsigned(value), bits, cause),
                    )
                })?;
                Ok(Scalar::Unsigned(value))
            }
            ReadHint::Value(Shape::Float32) => text.parse().map(Scalar::Float32).map_err(|cause| {
                self.source
                    .caused(path, offset, "expected a floating-point value", cause)
            }),
            ReadHint::Value(Shape::Float64) => text.parse().map(Scalar::Float64).map_err(|cause| {
                self.source
                    .caused(path, offset, "expected a floating-point value", cause)
            }),
            ReadHint::Value(Shape::Char) => {
                let mut chars = text.chars();
                match (chars.next(), chars.next()) {
                    (Some(value), None) => Ok(Scalar::Char(value)),
                    _ => Err(refusal("expected one Unicode scalar")),
                }
            }
            ReadHint::Value(Shape::Unit) if text.is_empty() => Ok(Scalar::Unit),
            ReadHint::Value(Shape::Unit) => Err(refusal("expected empty element text")),
            _ => Ok(Scalar::Text(text)),
        }
    }
}

/// Accept an integer that the requested model width holds. Widths without a
/// native integer type here (128 and above) hold every parsed value.
fn fits_signed(bits: u32, value: i128) -> Result<(), std::num::TryFromIntError> {
    match bits {
        8 => i8::try_from(value).map(drop),
        16 => i16::try_from(value).map(drop),
        32 => i32::try_from(value).map(drop),
        64 => i64::try_from(value).map(drop),
        _ => Ok(()),
    }
}

/// The unsigned counterpart of [`fits_signed`].
fn fits_unsigned(bits: u32, value: u128) -> Result<(), std::num::TryFromIntError> {
    match bits {
        8 => u8::try_from(value).map(drop),
        16 => u16::try_from(value).map(drop),
        32 => u32::try_from(value).map(drop),
        64 => u64::try_from(value).map(drop),
        _ => Ok(()),
    }
}

impl<'de> ValueReader<'de> for Reader<'de> {
    fn read(
        &mut self,
        path: &ModelPath<'_>,
        hint: ReadHint,
    ) -> Result<Option<Event<'de>>, ModelError> {
        if self.wrapped_until.last() == Some(&self.at) {
            self.wrapped_until.pop();
            return Ok(Some(Event::End));
        }
        if let Some(wrapper) = self.wrapper(path, hint)? {
            return Ok(Some(wrapper));
        }
        let Some(token) = self.events.next() else {
            return Ok(None);
        };
        self.at += 1;
        let event = match token {
            Token::Field(field) => Event::Field(Cow::Borrowed(field)),
            Token::End => Event::End,
            Token::Text(text, offset) => Event::Scalar(self.scalar(path, hint, text, offset)?),
            Token::Begin { kind, .. } => Event::Begin {
                kind: match kind {
                    Kind::Record => Compound::Record,
                    Kind::Sequence => Compound::Sequence,
                    Kind::Variant(name) => Compound::Variant {
                        name: Cow::Borrowed(name),
                        ordinal: None,
                        shape: VariantShape::Newtype,
                    },
                },
                members: None,
            },
        };
        Ok(Some(event))
    }
}

enum Task<'source, 'doc, 'de> {
    Element(Node<'doc, 'source>, &'static Element),
    Attribute(&'doc str, usize),
    Token(Token<'de>),
    Enter(Segment),
    Leave,
}

struct Projector<'source, 'doc, 'de> {
    source: &'source Source<'de>,
    tokens: Vec<Token<'de>>,
    last_layout: Option<&'static Element>,
    tasks: Vec<Task<'source, 'doc, 'de>>,
    open: Vec<usize>,
    at: Vec<Segment>,
    account: Account,
    path: ModelPath<'static>,
}

fn has_name(node: Node<'_, '_>, name: Name) -> bool {
    let actual = node.tag_name();
    name.matches(actual.namespace(), actual.name())
}

impl<'source, 'doc, 'de> Projector<'source, 'doc, 'de> {
    fn new(source: &'source Source<'de>, codec: Xml) -> Self {
        Self {
            source,
            tokens: Vec::new(),
            last_layout: None,
            tasks: Vec::new(),
            open: Vec::new(),
            at: Vec::new(),
            account: Account::new(codec.limits.max_model_bytes),
            path: ModelPath::root(),
        }
    }

    fn task(&mut self, task: Task<'source, 'doc, 'de>) -> Result<(), ModelError> {
        self.account
            .admit(&self.path, |mem| mem.push(&mut self.tasks, task))
    }

    fn walk(
        &mut self,
        root: Node<'doc, 'source>,
        layout: &'static Element,
    ) -> Result<(), ModelError> {
        let result = self.drain(root, layout);
        result.map_err(|error| locate(error, &self.at))
    }

    fn enter(&mut self, segment: Segment) -> Result<(), ModelError> {
        self.account
            .admit(&self.path, |mem| mem.push(&mut self.at, segment))
    }

    fn drain(
        &mut self,
        root: Node<'doc, 'source>,
        layout: &'static Element,
    ) -> Result<(), ModelError> {
        self.task(Task::Element(root, layout))?;
        while let Some(task) = self.tasks.pop() {
            match task {
                Task::Element(node, layout) => self.element(node, layout)?,
                Task::Attribute(text, offset) => {
                    let value = self.attribute_text(text)?;
                    self.token(Token::Text(value, offset))?;
                }
                Task::Token(token) => self.token(token)?,
                Task::Enter(segment) => self.enter(segment)?,
                Task::Leave => {
                    self.at.pop();
                }
            }
        }
        Ok(())
    }

    fn attribute_text(&mut self, text: &str) -> Result<Cow<'de, str>, ModelError> {
        // Only the original UTF-8 input outlives the parsed tree. Recover
        // its slice for verbatim attributes. Normalized or transcoded text
        // must be retained before the tree goes away.
        if let Cow::Borrowed(input) = self.source.text
            && let Some(start) = text.as_ptr().addr().checked_sub(input.as_ptr().addr())
            && let Some(end) = start.checked_add(text.len())
            && let Some(raw) = input.get(start..end)
            && raw == text
        {
            return Ok(Cow::Borrowed(raw));
        }
        let mut owned = String::new();
        self.append(&mut owned, text)?;
        Ok(Cow::Owned(owned))
    }

    fn token(&mut self, token: Token<'de>) -> Result<(), ModelError> {
        match token {
            Token::Begin { .. } => {
                self.account.admit(&self.path, |mem| {
                    mem.push(&mut self.open, self.tokens.len())
                })?;
            }
            Token::End => {
                let index = self
                    .open
                    .pop()
                    .ok_or_else(|| ModelError::mismatch(&self.path, "a complete XML projection"))?;
                let after = self.tokens.len() + 1;
                let Token::Begin { after: end, .. } = &mut self.tokens[index] else {
                    return Err(ModelError::mismatch(
                        &self.path,
                        "an open XML projection event",
                    ));
                };
                *end = after;
            }
            _ => {}
        }
        self.account
            .admit(&self.path, |mem| mem.push(&mut self.tokens, token))
    }

    fn field(&mut self, field: &'static str) -> Result<(), ModelError> {
        self.task(Task::Token(Token::Field(field)))
    }

    fn begin(&mut self, kind: Kind) -> Result<(), ModelError> {
        self.task(Task::Token(Token::Begin { kind, after: 0 }))
    }

    fn end(&mut self) -> Result<(), ModelError> {
        self.task(Task::Token(Token::End))
    }

    fn append(&mut self, value: &mut String, text: &str) -> Result<(), ModelError> {
        self.account
            .admit(&self.path, |mem| mem.push_str(value, text))
    }

    fn refuse(&self, offset: usize, reason: &'static str) -> ModelError {
        self.source.refusal(&self.path, offset, reason)
    }

    fn element(
        &mut self,
        node: Node<'doc, 'source>,
        layout: &'static Element,
    ) -> Result<(), ModelError> {
        if self
            .last_layout
            .is_none_or(|prior| !std::ptr::eq(prior, layout))
        {
            if !layout.valid() {
                return Err(self.refuse(node.offset(), "ambiguous or invalid XML layout"));
            }
            self.last_layout = Some(layout);
        }
        if !has_name(node, layout.name()) {
            return Err(self.refuse(node.offset(), "unexpected expanded element name"));
        }
        let start = self.tasks.len();
        match *layout {
            Element::Scalar(_) => {
                if let Some(attribute) = node.attributes().first() {
                    return Err(self.refuse(attribute.offset(), "an attribute has no model field"));
                }
                self.scalar_text(node)?;
            }
            Element::Record {
                attributes,
                content,
                ..
            } => {
                self.begin(Kind::Record)?;
                for attribute in node.attributes() {
                    let entry = attributes
                        .iter()
                        .find(|item| item.name.matches(attribute.namespace(), attribute.name()));
                    let Some(entry) = entry else {
                        return Err(
                            self.refuse(attribute.offset(), "an attribute has no model field")
                        );
                    };
                    self.field(entry.field)?;
                    self.task(Task::Attribute(attribute.value(), attribute.offset()))?;
                }
                self.content(node, content)?;
                self.end()?;
            }
        }
        self.tasks[start..].reverse();
        Ok(())
    }

    fn content(&mut self, node: Node<'doc, 'source>, content: Content) -> Result<(), ModelError> {
        match content {
            Content::Text { field } => {
                self.field(field)?;
                self.enter(Segment::Field(field))?;
                self.scalar_text(node)?;
                self.at.pop();
                Ok(())
            }
            Content::Children(groups) => self.groups(node, groups),
            Content::Ordered { field, items } => {
                self.field(field)?;
                self.begin(Kind::Sequence)?;
                self.enter(Segment::Field(field))?;
                self.task(Task::Enter(Segment::Field(field)))?;
                self.ordered(node, items)?;
                self.at.pop();
                self.task(Task::Leave)?;
                self.end()
            }
        }
    }

    fn scalar_text(&mut self, node: Node<'doc, 'source>) -> Result<(), ModelError> {
        let mut value = String::new();
        let mut offset = None;
        for child in node.children() {
            if child.is_element() {
                return Err(self.refuse(
                    child.offset(),
                    "child elements cannot be represented as element text",
                ));
            }
            if child.is_text()
                && let Some(text) = child.text()
            {
                offset.get_or_insert_with(|| child.offset());
                self.append(&mut value, text)?;
            }
        }
        self.task(Task::Token(Token::Text(
            Cow::Owned(value),
            offset.unwrap_or_else(|| node.offset()),
        )))
    }

    fn groups(
        &mut self,
        node: Node<'doc, 'source>,
        groups: &'static [Child],
    ) -> Result<(), ModelError> {
        for child in node.children().filter(Node::is_text) {
            // XML 1.0 production [3] uses the same four bytes as this terminal.
            if child.text().is_some_and(|value| !value.bytes().all(is_ws)) {
                return Err(self.refuse(
                    child.offset(),
                    "character data requires an ordered-content mapping",
                ));
            }
        }
        let mut children = node.children().filter(Node::is_element).peekable();
        for group in groups {
            if group.repeated {
                self.field(group.field)?;
                self.begin(Kind::Sequence)?;
                self.task(Task::Enter(Segment::Field(group.field)))?;
                let mut index = 0;
                while let Some(child) =
                    children.next_if(|child| has_name(*child, group.element.name()))
                {
                    self.task(Task::Enter(Segment::Index(index)))?;
                    self.task(Task::Element(child, group.element))?;
                    self.task(Task::Leave)?;
                    index += 1;
                }
                self.task(Task::Leave)?;
                self.end()?;
            } else if let Some(child) =
                children.next_if(|child| has_name(*child, group.element.name()))
            {
                self.field(group.field)?;
                self.task(Task::Enter(Segment::Field(group.field)))?;
                self.task(Task::Element(child, group.element))?;
                self.task(Task::Leave)?;
            }
        }
        if let Some(child) = children.next() {
            return Err(self.refuse(
                child.offset(),
                "unmapped, repeated or out-of-order child element",
            ));
        }
        Ok(())
    }

    fn ordered(
        &mut self,
        node: Node<'doc, 'source>,
        items: &'static [Item],
    ) -> Result<(), ModelError> {
        let text_variant = items
            .iter()
            .find(|item| item.child().is_none())
            .map(|item| item.variant());
        let mut value = String::new();
        let mut offset = 0;
        let mut index = 0;
        for child in node.children() {
            if child.is_text()
                && let Some(text) = child.text().filter(|text| !text.is_empty())
            {
                if value.is_empty() {
                    offset = child.offset();
                }
                self.append(&mut value, text)?;
            } else if child.is_element() {
                self.ordered_text(text_variant, std::mem::take(&mut value), offset, &mut index)?;
                let matched = items.iter().find_map(|item| {
                    item.child()
                        .filter(|layout| has_name(child, layout.name()))
                        .map(|layout| (item.variant(), layout))
                });
                self.enter(Segment::Index(index))?;
                let Some((variant, layout)) = matched else {
                    return Err(self.refuse(
                        child.offset(),
                        "child element has no ordered-content variant",
                    ));
                };
                self.at.pop();
                self.task(Task::Enter(Segment::Index(index)))?;
                self.begin(Kind::Variant(variant))?;
                self.task(Task::Element(child, layout))?;
                self.end()?;
                self.task(Task::Leave)?;
                index += 1;
            }
        }
        self.ordered_text(text_variant, value, offset, &mut index)
    }

    fn ordered_text(
        &mut self,
        variant: Option<&'static str>,
        value: String,
        offset: usize,
        index: &mut usize,
    ) -> Result<(), ModelError> {
        if value.is_empty() {
            return Ok(());
        }
        let Some(variant) = variant else {
            self.enter(Segment::Index(*index))?;
            return Err(self.refuse(offset, "character data has no ordered-content variant"));
        };
        self.task(Task::Enter(Segment::Index(*index)))?;
        self.begin(Kind::Variant(variant))?;
        self.task(Task::Token(Token::Text(Cow::Owned(value), offset)))?;
        self.end()?;
        self.task(Task::Leave)?;
        *index += 1;
        Ok(())
    }
}
