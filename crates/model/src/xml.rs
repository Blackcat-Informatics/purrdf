// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! A typed XML document codec with an explicit, namespace-aware mapping.
//!
//! Model field and variant names are independent of XML names. See [`Xml`]
//! for the root layout, [`Element`] for the distinction between a scalar and
//! a record, and [`Content`] for ordered and grouped children.
//!
//! ```
//! use purrdf_model::xml::{Element, Limits, Name, Xml};
//! use purrdf_model::{InputLimits, decode, encode};
//!
//! static LABEL: Element = Element::Scalar(Name {
//!     namespace: Some("https://example.org/labels"),
//!     local: "label",
//! });
//! let xml = Xml::new(&LABEL, Limits::default());
//! let limits = InputLimits { max_bytes: 4_096 };
//! let value: String = decode(
//!     &xml,
//!     br#"<d:label xmlns:d="https://example.org/labels">cat &amp; dog</d:label>"#,
//!     limits,
//! )?;
//! assert_eq!(value, "cat & dog");
//! let mut fresh = Vec::new();
//! encode(&xml, &value, &mut fresh)?;
//! assert_eq!(decode::<String>(&xml, &fresh, limits)?, value);
//! # Ok::<(), purrdf_model::ModelError>(())
//! ```

use std::fmt;

use purrdf_lex::allocation::{Ceiling, Memory, Resident};
use purrdf_lex::terminals::is_ncname;
use purrdf_lex::xml::{DEFAULT_MAX_DEPTH, XMLNS_NAMESPACE};

use crate::{Codec, ModelError, ModelPath, PathSegment, Sink, StorageError};

mod read;
mod write;

pub use read::Reader;
pub use write::Writer;

/// An XML expanded name, independent of the document's namespace prefixes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Name {
    /// Namespace name, or no namespace. The empty string is not a name.
    pub namespace: Option<&'static str>,
    /// The XML local name, without a prefix.
    pub local: &'static str,
}

impl Name {
    fn valid(self, attribute: bool) -> bool {
        is_ncname(self.local)
            && !matches!(self.namespace, Some("" | XMLNS_NAMESPACE))
            && !(attribute && self.namespace.is_none() && self.local == "xmlns")
    }

    fn matches(self, namespace: Option<&str>, local: &str) -> bool {
        self.namespace == namespace && self.local == local
    }
}

/// The application field carrying one attribute value.
#[derive(Clone, Copy, Debug)]
pub struct Attribute {
    /// Application record field. A missing attribute emits no field.
    pub field: &'static str,
    /// Expanded attribute name. Unqualified attributes have no namespace,
    /// even on an element in a default namespace.
    pub name: Name,
}

/// One group of children of the same expanded name.
#[derive(Clone, Copy, Debug)]
pub struct Child {
    /// Application record field.
    pub field: &'static str,
    /// Layout of each child.
    pub element: &'static Element,
    /// Map all occurrences to a sequence, including an empty sequence.
    /// Otherwise map at most one occurrence and omit an absent field.
    pub repeated: bool,
}

/// An alternative in an ordered-content sequence.
#[derive(Clone, Copy, Debug)]
pub enum Item {
    /// A nonempty run of character data carried by a newtype variant.
    Text {
        /// Application variant name.
        variant: &'static str,
    },
    /// A child carried by a newtype variant.
    Child {
        /// Application variant name.
        variant: &'static str,
        /// Layout of the child inside the variant.
        element: &'static Element,
    },
}

impl Item {
    const fn variant(self) -> &'static str {
        match self {
            Self::Text { variant } | Self::Child { variant, .. } => variant,
        }
    }

    const fn child(self) -> Option<&'static Element> {
        match self {
            Self::Text { .. } => None,
            Self::Child { element, .. } => Some(element),
        }
    }
}

/// How an element record represents its content.
#[derive(Clone, Copy, Debug)]
pub enum Content {
    /// Place the element's complete character data in one scalar field.
    /// Child elements are refused.
    Text {
        /// Application record field.
        field: &'static str,
    },
    /// Place consecutive groups of child elements in separate fields, in
    /// this layout's order. XML whitespace between groups is formatting.
    /// Other character data or a child occurring out of order is refused.
    Children(&'static [Child]),
    /// Use one sequence of newtype variants. Each child or run of character
    /// data contributes one member in document order, including whitespace.
    Ordered {
        /// Application record field.
        field: &'static str,
        /// The distinct XML children and optional text variant.
        items: &'static [Item],
    },
}

/// The mapping for one element and its content.
#[derive(Clone, Copy, Debug)]
pub enum Element {
    /// A scalar carried as character data, without attributes or children.
    Scalar(Name),
    /// A model record whose mapped attributes and content stay distinct.
    Record {
        /// Expanded element name.
        name: Name,
        /// Attributes in the order in which the writer emits them.
        attributes: &'static [Attribute],
        /// How to represent the element's contents.
        content: Content,
    },
}

impl Element {
    const fn name(self) -> Name {
        match self {
            Self::Scalar(name) | Self::Record { name, .. } => name,
        }
    }

    fn valid(self) -> bool {
        if !self.name().valid(false) {
            return false;
        }
        let Self::Record {
            attributes,
            content,
            ..
        } = self
        else {
            return true;
        };
        for (i, attr) in attributes.iter().enumerate() {
            if !attr.name.valid(true)
                || attributes[..i]
                    .iter()
                    .any(|a| a.name == attr.name || a.field == attr.field)
            {
                return false;
            }
        }
        let field_free = |field| !attributes.iter().any(|attribute| attribute.field == field);
        match content {
            Content::Text { field } => field_free(field),
            Content::Children(children) => children.iter().enumerate().all(|(i, child)| {
                field_free(child.field)
                    && !children[..i].iter().any(|other| {
                        other.field == child.field || other.element.name() == child.element.name()
                    })
            }),
            Content::Ordered { field, items } => {
                field_free(field)
                    && items.iter().enumerate().all(|(i, item)| {
                        !items[..i].iter().any(|other| {
                            other.variant() == item.variant()
                                || other.child().map(|element| element.name())
                                    == item.child().map(|element| element.name())
                        })
                    })
            }
        }
    }
}

/// Resource limits for one typed XML operation.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Deepest XML element accepted. The root has depth one.
    pub max_depth: usize,
    /// Maximum adapter storage for model events, their staging and text.
    /// This does not count Lex's native document or transcoded source.
    pub max_model_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_depth: DEFAULT_MAX_DEPTH,
            max_model_bytes: 64 * 1024 * 1024,
        }
    }
}

/// Maps one XML document to one typed application value and back.
///
/// The reader uses Lex's non-validating XML 1.0 processor with document type
/// declarations refused. It maps expanded names, never the authored prefix.
/// Comments and processing instructions are not model data. The writer
/// emits fresh UTF-8 with deterministic prefixes and no formatting indent.
#[derive(Clone, Copy, Debug)]
pub struct Xml {
    root: &'static Element,
    limits: Limits,
}

impl Xml {
    /// Select the explicit root layout and the operation's resource limits.
    #[must_use]
    pub const fn new(root: &'static Element, limits: Limits) -> Self {
        Self { root, limits }
    }
}

/// An otherwise well-formed XML document that the requested mapping refuses.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MappingError {
    /// Byte offset in the original encoded source.
    pub byte_offset: usize,
    /// The mapping rule that the value does not satisfy.
    pub reason: &'static str,
}

impl fmt::Display for MappingError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "at input byte {}: {}", self.byte_offset, self.reason)
    }
}

impl std::error::Error for MappingError {}

impl thin_rust_error::StructuredError for MappingError {
    thin_rust_error::error_visit! {
        @record self { byte_offset, reason } => "xml-model-mapping" {
            "byte_offset" => ByteCount(self.byte_offset as u128),
            "reason" => Text(self.reason)
        }
    }
}

impl Codec for Xml {
    type Reader<'codec, 'de> = Reader<'de>;
    type Writer<'codec, 'out, S: Sink + ?Sized + 'out> = Writer<'out, S>;

    fn reader<'de>(&self, input: &'de [u8]) -> Result<Self::Reader<'_, 'de>, ModelError> {
        Reader::open(*self, input)
    }

    fn writer<'out, S: Sink + ?Sized + 'out>(
        &self,
        sink: &'out mut S,
    ) -> Result<Self::Writer<'_, 'out, S>, ModelError> {
        Ok(Writer::new(*self, sink))
    }
}

/// One step from the root model value to the value being projected.
#[derive(Clone, Copy)]
enum Segment {
    Field(&'static str),
    Index(usize),
}

/// Append the steps in `at` to the path an error already carries, keeping
/// any storage refusal that replaced the path.
fn locate(mut error: ModelError, at: &[Segment]) -> ModelError {
    if let Ok(location) = &mut error.path {
        let path = &mut location.segments;
        let mut resident = Resident;
        let mut memory = Memory::resume(&mut resident, path.capacity() * size_of::<PathSegment>());
        for segment in at {
            let segment = match segment {
                Segment::Field(field) => PathSegment::Field(field),
                Segment::Index(index) => PathSegment::Index(*index),
            };
            if let Err(refusal) = memory.push(path, segment) {
                error.path = Err(refusal);
                break;
            }
        }
    }
    error
}

struct Account {
    ceiling: Ceiling,
    live: usize,
}

impl Account {
    const fn new(max: usize) -> Self {
        Self {
            ceiling: Ceiling(max),
            live: 0,
        }
    }

    fn admit<T>(
        &mut self,
        path: &ModelPath<'_>,
        apply: impl FnOnce(&mut Memory<'_, Ceiling>) -> Result<T, StorageError>,
    ) -> Result<T, ModelError> {
        let mut memory = Memory::resume(&mut self.ceiling, self.live);
        let value = apply(&mut memory);
        self.live = memory.admitted_bytes();
        value.map_err(|cause| ModelError::storage(path, cause))
    }
}
