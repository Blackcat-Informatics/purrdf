// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Typed resources in one RDF graph. The caller supplies vocabulary and identity.
//!
//! A mapping describes the same fields for reading and writing. A graph
//! companion handles RDF-only values without changing the neutral model
//! events. Ordinary canonical literals can use neutral model traits through
//! [ModelLiteral]. Use [TermValue] for original lexical identity, including
//! language direction, blank scope and nested triple terms.
//!
//! [read_resource] sees ordinary class and property assertions only in the
//! selected graph. RDF list spines are read in that graph. Links carry their
//! graph and are never followed implicitly. Reification and annotations stay
//! in their physical native layer, with the assertion state of each target
//! recorded separately. [write_resource] builds and freezes a new dataset.
//! A refusal publishes no dataset and never changes an existing one.

use core::marker::PhantomData;
use std::borrow::Cow;

pub use purrdf_core::DatasetView;
use purrdf_core::{GraphSelector, RecordValues, TermValue};
use purrdf_lex::allocation::{Memory, Resident};
use purrdf_model::{Describe, DescriptionFn};
use purrdf_xsd::XsdDatatype;

mod edit;
mod error;
mod layout;
mod literal;
mod model;
pub use model::{NativeTerm, ResourceField};
mod read;
mod write;

pub use edit::{EditError, ResourceEdit, ResourceEditPlan, open_resource_edit};
pub use error::{Fault, FieldFailure, FieldFault, FieldLocation, ReadError, ValueError};
pub use layout::{LayoutBinding, LayoutTermError, TermFidelity};
pub use literal::ModelLiteral;
pub use read::{ResourceReader, read_resource};
pub use write::{ResourceWriter, write_resource};

/// How a declared property selects its ordinary assertions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Cardinality {
    /// Exactly one object.
    Scalar,
    /// Zero or one object.
    Optional,
    /// An unordered set of distinct native objects.
    Set,
    /// Exactly one head, including RDF nil for an empty list.
    List,
}

/// RDF value information used by a declared property.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum ValueKind<'a> {
    /// Preserve the original dataset-independent native term.
    Native,
    /// Use a canonical XSD literal and the corresponding neutral model shape.
    Literal {
        /// Exact datatype to read and write.
        datatype: XsdDatatype,
        /// Neutral description of a single member.
        describe: DescriptionFn,
    },
    /// An IRI or scoped blank reference within the selected graph.
    Reference {
        /// Expected class when the caller follows the reference.
        class: &'a str,
    },
}

/// One field of a resource mapping.
#[derive(Clone, Copy, Debug)]
pub struct Field<'a> {
    /// Stable name used by the model and diagnostics.
    pub name: &'static str,
    /// Exact caller-supplied predicate IRI.
    pub predicate: &'a str,
    /// Number and interpretation of the property's objects.
    pub cardinality: Cardinality,
    /// Representation of one object or collection member.
    pub value: ValueKind<'a>,
}

impl<'a> Field<'a> {
    /// Declare a canonical literal field whose neutral description comes from
    /// the application type. The native mapping validates its IRIs and the
    /// literal operation checks the datatype and model shape.
    #[must_use]
    pub const fn literal<T: Describe>(
        name: &'static str,
        predicate: &'a str,
        cardinality: Cardinality,
        datatype: XsdDatatype,
    ) -> Self {
        Self {
            name,
            predicate,
            cardinality,
            value: ValueKind::Literal {
                datatype,
                describe: T::describe,
            },
        }
    }
}

/// The vocabulary and declared field contract of a resource type.
#[derive(Clone, Debug)]
pub struct Mapping<'a> {
    class: &'a str,
    fields: &'a [Field<'a>],
    by_name: Vec<usize>,
}

impl<'a> Mapping<'a> {
    /// Validate and borrow the mapping. A field name and predicate each
    /// identify only one field. The class assertion owns the RDF type predicate.
    ///
    /// # Errors
    /// Refuses invalid vocabulary, empty names, competing field bindings or
    /// a field that binds the class assertion's predicate.
    pub fn new(class: &'a str, fields: &'a [Field<'a>]) -> Result<Self, Fault> {
        const LINEAR_FIELDS: usize = 12;
        validate_iri(class)?;
        let mut by_name = Vec::new();
        if fields.len() > LINEAR_FIELDS {
            Memory::new(&mut Resident).reserve(&mut by_name, fields.len())?;
            by_name.extend(0..fields.len());
            by_name.sort_unstable_by_key(|&i| fields[i].predicate);
            if by_name
                .windows(2)
                .any(|pair| fields[pair[0]].predicate == fields[pair[1]].predicate)
            {
                return Err(Fault::Mapping("field names and predicates must be unique"));
            }
            by_name.sort_unstable_by_key(|&i| fields[i].name);
            if by_name
                .windows(2)
                .any(|pair| fields[pair[0]].name == fields[pair[1]].name)
            {
                return Err(Fault::Mapping("field names and predicates must be unique"));
            }
        }
        for (index, field) in fields.iter().enumerate() {
            validate_iri(field.predicate)?;
            if field.predicate == purrdf_iri::vocab::rdf::TYPE {
                return Err(Fault::Mapping(
                    "the class assertion owns the RDF type predicate",
                ));
            }
            if let ValueKind::Reference { class } = field.value {
                validate_iri(class)?;
            }
            if field.name.is_empty() {
                return Err(Fault::Mapping("a field name is empty"));
            }
            if by_name.is_empty()
                && fields[..index].iter().any(|earlier| {
                    earlier.name == field.name || earlier.predicate == field.predicate
                })
            {
                return Err(Fault::Mapping("field names and predicates must be unique"));
            }
        }
        Ok(Self {
            class,
            fields,
            by_name,
        })
    }

    /// The exact RDF class assertion required by this mapping.
    pub const fn class(&self) -> &'a str {
        self.class
    }

    /// Declared field order and graph property bindings.
    pub const fn fields(&self) -> &'a [Field<'a>] {
        self.fields
    }

    fn field(&self, name: &'static str) -> Result<(usize, &Field<'a>), Fault> {
        let index = if self.by_name.is_empty() {
            self.fields.iter().position(|field| field.name == name)
        } else {
            self.by_name
                .binary_search_by_key(&name, |&i| self.fields[i].name)
                .ok()
                .map(|i| self.by_name[i])
        }
        .ok_or(Fault::UnknownField(name))?;
        Ok((index, &self.fields[index]))
    }
}

/// An owned resource identity. Its terms do not contain dataset-local IDs.
#[derive(Debug)]
pub struct ResourceRef<T> {
    subject: TermValue,
    graph: GraphSelector,
    target_class: Option<String>,
    model: PhantomData<fn() -> T>,
}

impl<T> ResourceRef<T> {
    /// Address an IRI or scoped blank in the default graph or a named graph.
    ///
    /// # Errors
    /// Refuses wildcard graph selection, non-resource terms and invalid IRIs.
    pub fn new(subject: TermValue, graph: GraphSelector) -> Result<Self, Fault> {
        validate_resource(&subject)?;
        validate_graph(&graph)?;
        Ok(Self {
            subject,
            graph,
            target_class: None,
            model: PhantomData,
        })
    }

    /// The preserved subject value.
    pub const fn subject(&self) -> &TermValue {
        &self.subject
    }

    /// The preserved exact graph selector.
    pub const fn graph(&self) -> &GraphSelector {
        &self.graph
    }

    /// Class declared by the originating field, if this is a decoded link.
    pub fn target_class(&self) -> Option<&str> {
        self.target_class.as_deref()
    }

    /// Explicitly look up the target under this link's graph and class contract.
    ///
    /// # Errors
    /// Propagates the target mapping, typed value or native dataset failure.
    pub fn follow<D: DatasetView>(
        &self,
        view: &D,
        mapping: &Mapping<'_>,
    ) -> Result<Option<ReadResource<T>>, ReadError<D::ReadError>>
    where
        T: ResourceModel,
    {
        read_resource(view, mapping, self)
    }

    fn check_class(&self, mapping: &Mapping<'_>) -> Result<(), Fault> {
        if self
            .target_class()
            .is_some_and(|class| class != mapping.class)
        {
            return Err(Fault::Mapping(
                "reference target class does not match the mapping",
            ));
        }
        Ok(())
    }
}

/// Graph-specific companion to the neutral model traits. A field is addressed
/// by its declared name in both directions; its graph binding is not repeated
/// in this implementation.
pub trait ResourceModel: Sized {
    /// Construct the local value without following its references.
    ///
    /// # Errors
    /// Propagates the original field or dataset refusal.
    fn read<D: DatasetView>(
        reader: &mut ResourceReader<'_, D>,
    ) -> Result<Self, ReadError<D::ReadError>>;

    /// Provide the typed values of all declared fields.
    ///
    /// # Errors
    /// Propagates a mapping, value or native storage refusal.
    fn write(&self, writer: &mut ResourceWriter<'_>) -> Result<(), Fault>;
}

/// Conversion of one native object or list member through a declared field.
pub trait ResourceTerm: Sized {
    /// Read the original term in the field's value representation.
    ///
    /// # Errors
    /// Returns an incompatible term, unsupported value or native conversion failure.
    fn from_term(
        term: TermValue,
        kind: ValueKind<'_>,
        graph: &GraphSelector,
    ) -> Result<Self, ValueError>;

    /// Borrow or produce a native term for this field.
    ///
    /// # Errors
    /// Refuses an incompatible representation, foreign graph link or invalid value.
    fn to_term(
        &self,
        kind: ValueKind<'_>,
        graph: &GraphSelector,
    ) -> Result<Cow<'_, TermValue>, ValueError>;
}

impl ResourceTerm for TermValue {
    fn from_term(
        term: TermValue,
        kind: ValueKind<'_>,
        _: &GraphSelector,
    ) -> Result<Self, ValueError> {
        match kind {
            ValueKind::Native => Ok(term),
            _ => Err(ValueError::Representation),
        }
    }

    fn to_term(
        &self,
        kind: ValueKind<'_>,
        _: &GraphSelector,
    ) -> Result<Cow<'_, TermValue>, ValueError> {
        match kind {
            ValueKind::Native => Ok(Cow::Borrowed(self)),
            _ => Err(ValueError::Representation),
        }
    }
}

impl<T> ResourceTerm for ResourceRef<T> {
    fn from_term(
        term: TermValue,
        kind: ValueKind<'_>,
        graph: &GraphSelector,
    ) -> Result<Self, ValueError> {
        let ValueKind::Reference { class } = kind else {
            return Err(ValueError::Representation);
        };
        validate_resource(&term).map_err(|_| ValueError::Representation)?;
        validate_graph(graph).map_err(|_| ValueError::Representation)?;
        validate_iri(class).map_err(|_| ValueError::Representation)?;
        Ok(Self {
            subject: term,
            graph: copy_graph(graph)?,
            target_class: Some(text(class)?),
            model: PhantomData,
        })
    }

    fn to_term(
        &self,
        kind: ValueKind<'_>,
        graph: &GraphSelector,
    ) -> Result<Cow<'_, TermValue>, ValueError> {
        let ValueKind::Reference { class } = kind else {
            return Err(ValueError::Representation);
        };
        if self.graph != *graph || self.target_class().is_some_and(|target| target != class) {
            return Err(ValueError::ReferenceIdentity);
        }
        Ok(Cow::Borrowed(&self.subject))
    }
}

/// One physical reifier binding and the exact ordinary assertion state of
/// its quoted target in the binding's graph.
#[derive(Debug)]
pub struct Reification {
    /// Native reifier row, not an inferred ordinary assertion.
    pub binding: RecordValues,
    /// Whether the quoted statement appears in the ordinary statement table.
    /// A write requires the same observation to hold in the resulting graph.
    pub asserted: bool,
}

/// The native identity and object of a physical RDF collection cell.
#[derive(Debug)]
pub struct ListCell {
    /// Original IRI or scoped blank cons cell.
    pub identity: TermValue,
    /// Original object of this cell's first edge.
    pub member: TermValue,
}

/// The physical spine of a mapped RDF list, in its original member order.
#[derive(Debug)]
pub struct ListSpine {
    /// Declared field name.
    pub field: &'static str,
    /// Exact mapped predicate IRI.
    pub predicate: String,
    /// Original cons cells, excluding the terminator.
    pub cells: Vec<ListCell>,
}

#[derive(Debug)]
struct ListLayer {
    subject: TermValue,
    graph: GraphSelector,
    spines: Vec<ListSpine>,
}

/// Graph-scoped statement data associated with the declared resource fields.
#[derive(Debug, Default)]
pub struct StatementLayer {
    /// Reifications of the mapped class assertion, fields and list cells.
    /// Includes unasserted field and list targets in the selected graph.
    pub reifications: Vec<Reification>,
    /// Native annotation rows attached to the selected reifiers in this graph.
    pub annotations: Vec<RecordValues>,
    lists: Option<ListLayer>,
}

impl StatementLayer {
    /// Original list spines retained by a resource read. A new statement
    /// layer has no retained spines and requires fresh cells at write time.
    pub fn list_spines(&self) -> &[ListSpine] {
        self.lists.as_ref().map_or(&[], |layer| &layer.spines)
    }
}

/// A typed value and its separately preserved RDF statement layer.
#[derive(Debug)]
pub struct ReadResource<T> {
    /// The decoded resource fields.
    pub value: T,
    /// The native statement-layer evidence in the selected graph.
    pub statements: StatementLayer,
}

/// Check the graph selector used by typed resource reads and writes.
/// # Errors
/// Refuses wildcard selection and named graphs other than an absolute IRI
/// or a scoped blank node.
pub fn validate_graph(graph: &GraphSelector) -> Result<(), Fault> {
    match graph {
        GraphSelector::Default => Ok(()),
        GraphSelector::Named(name) => validate_resource(name),
        GraphSelector::Any => Err(Fault::Mapping("resource graph must be exact")),
    }
}

fn validate_resource(term: &TermValue) -> Result<(), Fault> {
    match term {
        TermValue::Iri(iri) => validate_iri(iri),
        TermValue::Blank { .. } => Ok(()),
        _ => Err(Fault::Mapping(
            "resource identity must be an IRI or scoped blank",
        )),
    }
}

fn validate_iri(iri: &str) -> Result<(), Fault> {
    if matches!(purrdf_iri::is_absolute(iri), Ok(true)) {
        Ok(())
    } else {
        Err(Fault::Mapping(
            "vocabulary and resource IRIs must be absolute",
        ))
    }
}

fn text(value: &str) -> Result<String, purrdf_lex::allocation::StorageError> {
    Memory::new(&mut Resident).string(value)
}

fn copy_graph(graph: &GraphSelector) -> Result<GraphSelector, std::collections::TryReserveError> {
    Ok(match graph {
        GraphSelector::Default => GraphSelector::Default,
        GraphSelector::Any => GraphSelector::Any,
        GraphSelector::Named(name) => GraphSelector::Named(name.try_clone()?),
    })
}
