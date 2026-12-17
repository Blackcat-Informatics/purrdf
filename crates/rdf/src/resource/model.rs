// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use super::{
    Cardinality, DatasetView, Fault, ModelLiteral, ReadError, ResourceReader, ResourceRef,
    ResourceTerm, ResourceWriter, ValueError, ValueKind, validate_iri,
};
use purrdf_core::{BlankScope, GraphSelector, RdfTextDirection, TermValue};
use purrdf_lex::allocation::{Memory, Resident};
use purrdf_model::{
    Decode, Describe, Description, Encode, Model, ModelError, ModelPath, ValueReader, ValueWriter,
};
use std::{borrow::Cow, ops::ControlFlow};

/// A model field bound by name to a caller-supplied resource mapping.
/// Scalars require one value, options at most one, and vectors use the
/// mapping's set or RDF list semantics.
pub trait ResourceField: Sized {
    /// Read the field in the selected graph.
    /// # Errors
    /// Returns mapping, cardinality, conversion and dataset failures.
    fn read_field<D: DatasetView>(
        reader: &mut ResourceReader<'_, D>,
        name: &'static str,
    ) -> Result<Self, ReadError<D::ReadError>>;

    /// Stage the field in the selected graph.
    /// # Errors
    /// Returns mapping, conversion and storage failures.
    fn write_field(&self, writer: &mut ResourceWriter<'_>, name: &'static str)
    -> Result<(), Fault>;
}

impl<T: ResourceTerm> ResourceField for T {
    fn read_field<D: DatasetView>(
        reader: &mut ResourceReader<'_, D>,
        name: &'static str,
    ) -> Result<Self, ReadError<D::ReadError>> {
        reader.scalar(name)
    }

    fn write_field(
        &self,
        writer: &mut ResourceWriter<'_>,
        name: &'static str,
    ) -> Result<(), Fault> {
        writer.scalar(name, self)
    }
}

impl<T: ResourceTerm> ResourceField for Option<T> {
    fn read_field<D: DatasetView>(
        reader: &mut ResourceReader<'_, D>,
        name: &'static str,
    ) -> Result<Self, ReadError<D::ReadError>> {
        reader.optional(name)
    }

    fn write_field(
        &self,
        writer: &mut ResourceWriter<'_>,
        name: &'static str,
    ) -> Result<(), Fault> {
        writer.optional(name, self.as_ref())
    }
}

impl<T: ResourceTerm> ResourceField for Vec<T> {
    fn read_field<D: DatasetView>(
        reader: &mut ResourceReader<'_, D>,
        name: &'static str,
    ) -> Result<Self, ReadError<D::ReadError>> {
        if reader.mapping.field(name)?.1.cardinality == Cardinality::List {
            reader.list(name)
        } else {
            reader.set(name)
        }
    }

    fn write_field(
        &self,
        writer: &mut ResourceWriter<'_>,
        name: &'static str,
    ) -> Result<(), Fault> {
        if writer.mapping.field(name)?.1.cardinality == Cardinality::List {
            writer.list(name, self)
        } else {
            writer.set(name, self)
        }
    }
}

impl<T: Describe> Describe for ModelLiteral<T> {
    fn describe() -> Description {
        T::describe()
    }
}

impl<T: Encode> Encode for ModelLiteral<T> {
    fn encode(&self, path: &ModelPath<'_>, writer: &mut dyn ValueWriter) -> Result<(), ModelError> {
        self.0.encode(path, writer)
    }
}

impl<'de, T: Decode<'de>> Decode<'de> for ModelLiteral<T> {
    fn decode(path: &ModelPath<'_>, reader: &mut dyn ValueReader<'de>) -> Result<Self, ModelError> {
        T::decode(path, reader).map(Self)
    }
}

/// A lossless RDF term in a document or resource. Documents carry a preorder
/// sequence with three children per triple, preserving scope, lexical form,
/// datatype, language and direction independently of dataset-local IDs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeTerm(pub TermValue);

impl ResourceTerm for NativeTerm {
    fn from_term(
        term: TermValue,
        kind: ValueKind<'_>,
        graph: &GraphSelector,
    ) -> Result<Self, ValueError> {
        TermValue::from_term(term, kind, graph).map(Self)
    }
    fn to_term(
        &self,
        kind: ValueKind<'_>,
        graph: &GraphSelector,
    ) -> Result<Cow<'_, TermValue>, ValueError> {
        self.0.to_term(kind, graph)
    }
}

#[derive(Model)]
enum Part<S> {
    Iri(S),
    Blank {
        label: S,
        scope: u32,
    },
    Literal {
        lexical: S,
        datatype: S,
        language: Option<S>,
        direction: Option<S>,
    },
    Triple,
}

fn validate_node(term: &TermValue, path: &ModelPath<'_>) -> Result<(), ModelError> {
    match term {
        TermValue::Iri(iri) => {
            validate_iri(iri).map_err(|cause| ModelError::malformed(path, "absolute IRI", cause))
        }
        TermValue::Blank { label, .. } => crate::projections::validate_blank_label(label)
            .map_err(|cause| ModelError::malformed(path, "blank label", cause)),
        TermValue::Literal {
            datatype,
            language,
            direction,
            ..
        } => {
            crate::projections::validate_literal_identity(datatype, language.as_deref(), *direction)
                .map_err(|cause| ModelError::malformed(path, "RDF literal", cause))
        }
        TermValue::Triple { s, p, .. }
            if !matches!(&**s, TermValue::Iri(_) | TermValue::Blank { .. })
                || !matches!(&**p, TermValue::Iri(_)) =>
        {
            Err(ModelError::mismatch(
                path,
                "RDF triple subject and IRI predicate",
            ))
        }
        TermValue::Triple { .. } => Ok(()),
    }
}

fn parts<'a>(value: &'a TermValue, path: &ModelPath<'_>) -> Result<Vec<Part<&'a str>>, ModelError> {
    let mut parts = Vec::new();
    let outcome = value
        .visit_terms_with_memory(
            |term, memory| {
                if let Err(error) = validate_node(term, path) {
                    return Ok(ControlFlow::Break(error));
                }
                let part: Part<&str> = match term {
                    TermValue::Iri(iri) => Part::Iri(iri.as_str()),
                    TermValue::Blank { label, scope } => Part::Blank {
                        label,
                        scope: scope.0,
                    },
                    TermValue::Literal {
                        lexical_form,
                        datatype,
                        language,
                        direction,
                    } => Part::Literal {
                        lexical: lexical_form,
                        datatype,
                        language: language.as_deref(),
                        direction: direction.map(RdfTextDirection::as_str),
                    },
                    TermValue::Triple { .. } => Part::Triple,
                };
                memory.push(&mut parts, part)?;
                Ok(ControlFlow::Continue(()))
            },
            &mut Memory::new(&mut Resident),
        )
        .map_err(|cause| ModelError::storage(path, cause))?;
    match outcome {
        ControlFlow::Break(error) => Err(error),
        ControlFlow::Continue(()) => Ok(parts),
    }
}

fn assemble(parts: Vec<Part<String>>, path: &ModelPath<'_>) -> Result<TermValue, ModelError> {
    let mut stack = Vec::<TermValue>::new();
    let mut resident = Resident;
    let mut memory = Memory::new(&mut resident);
    let malformed = || ModelError::mismatch(path, "one complete RDF term");
    let storage = |cause| ModelError::storage(path, cause);
    for part in parts.into_iter().rev() {
        let term = match part {
            Part::Iri(iri) => TermValue::Iri(iri),
            Part::Blank { label, scope } => TermValue::Blank {
                label,
                scope: BlankScope(scope),
            },
            Part::Literal {
                lexical,
                datatype,
                language,
                direction,
            } => {
                let direction = direction
                    .as_deref()
                    .map(|token| {
                        RdfTextDirection::from_str_token(token)
                            .ok_or_else(|| ModelError::mismatch(path, "ltr or rtl"))
                    })
                    .transpose()?;
                TermValue::Literal {
                    lexical_form: lexical,
                    datatype,
                    language,
                    direction,
                }
            }
            Part::Triple => {
                let s = stack.pop().ok_or_else(malformed)?;
                let p = stack.pop().ok_or_else(malformed)?;
                let o = stack.pop().ok_or_else(malformed)?;
                TermValue::Triple {
                    s: memory.boxed(s).map_err(storage)?.into(),
                    p: memory.boxed(p).map_err(storage)?.into(),
                    o: memory.boxed(o).map_err(storage)?.into(),
                }
            }
        };
        validate_node(&term, path)?;
        memory.push(&mut stack, term).map_err(storage)?;
    }
    if stack.len() != 1 {
        return Err(malformed());
    }
    stack.pop().ok_or_else(malformed)
}

impl Describe for NativeTerm {
    fn describe() -> Description {
        Vec::<Part<String>>::describe()
    }
}
impl Encode for NativeTerm {
    fn encode(&self, path: &ModelPath<'_>, writer: &mut dyn ValueWriter) -> Result<(), ModelError> {
        parts(&self.0, path)?.encode(path, writer)
    }
}
impl<'de> Decode<'de> for NativeTerm {
    fn decode(path: &ModelPath<'_>, reader: &mut dyn ValueReader<'de>) -> Result<Self, ModelError> {
        assemble(Vec::decode(path, reader)?, path).map(Self)
    }
}

#[derive(Model)]
struct Link<S> {
    subject: Vec<Part<S>>,
    graph: Option<Vec<Part<S>>>,
    class: Option<S>,
}

impl<T> Describe for ResourceRef<T> {
    fn describe() -> Description {
        Link::<String>::describe()
    }
}
impl<T> Encode for ResourceRef<T> {
    fn encode(&self, path: &ModelPath<'_>, writer: &mut dyn ValueWriter) -> Result<(), ModelError> {
        let graph = match self.graph() {
            GraphSelector::Named(name) => Some(parts(name, path)?),
            GraphSelector::Default => None,
            GraphSelector::Any => return Err(ModelError::mismatch(path, "exact resource graph")),
        };
        Link {
            subject: parts(self.subject(), path)?,
            graph,
            class: self.target_class(),
        }
        .encode(path, writer)
    }
}
impl<'de, T> Decode<'de> for ResourceRef<T> {
    fn decode(path: &ModelPath<'_>, reader: &mut dyn ValueReader<'de>) -> Result<Self, ModelError> {
        let link = Link::<String>::decode(path, reader)?;
        let graph = match link.graph {
            None => GraphSelector::Default,
            Some(parts) => GraphSelector::Named(assemble(parts, path)?),
        };
        let mut reference = Self::new(assemble(link.subject, path)?, graph)
            .map_err(|cause| ModelError::malformed(path, "resource identity", cause))?;
        if let Some(class) = &link.class {
            validate_iri(class)
                .map_err(|cause| ModelError::malformed(path, "resource class", cause))?;
        }
        reference.target_class = link.class;
        Ok(reference)
    }
}
