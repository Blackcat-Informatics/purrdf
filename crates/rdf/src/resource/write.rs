// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::borrow::Cow;

use purrdf_core::{
    DatasetView, GraphMatch, GraphSelector, QuadIds, RdfDataset, RdfDatasetBuilder, RecordKind,
    RecordValues, TermId, TermRef, TermValue,
    backend::TermFactory,
    collections::{ListVocab, try_build_rdf_list},
};
use purrdf_iri::vocab::rdf;
use purrdf_lex::allocation::{Memory, Resident};

use super::{
    Cardinality, Fault, Field, FieldFault, ListSpine, Mapping, ResourceModel, ResourceRef,
    ResourceTerm, StatementLayer, validate_resource,
};

/// A write of the declared fields. Values are staged until the complete model
/// and graph are ready for native construction.
pub struct ResourceWriter<'a> {
    pub(super) mapping: &'a Mapping<'a>,
    subject: &'a TermValue,
    graph: &'a GraphSelector,
    pub(super) fields: Vec<Option<Vec<TermValue>>>,
}

purrdf_hash::debug_non_exhaustive!(ResourceWriter<'_> { subject, graph });

/// Write a typed resource and its statement layer into a fresh native dataset.
///
/// The list cell factory supplies an IRI or scoped blank for each ordered
/// member. The cell must be new to the selected graph, including terms supplied
/// by other fields and statement-layer rows. A retained list spine is replayed
/// from its original identities and must still match the mapped list values.
/// A mapped property that shares an ordinary row with a retained list must
/// supply the same object. The list terminator must not carry either list edge.
/// A reifier's assertion observation must match the final ordinary rows.
/// It does not add or remove any ordinary row.
///
/// # Errors
/// Refuses invalid mappings, fields, statement records, list cells or native
/// builder admission, including a mismatched assertion observation. No
/// partially built dataset is returned.
pub fn write_resource<T: ResourceModel>(
    mapping: &Mapping<'_>,
    reference: &ResourceRef<T>,
    value: &T,
    statements: &StatementLayer,
    mut list_cell: impl FnMut(&Field<'_>, usize) -> Result<TermValue, Fault>,
) -> Result<RdfDataset, Fault> {
    reference.check_class(mapping)?;
    if let Some(layer) = &statements.lists
        && (&layer.subject != reference.subject() || &layer.graph != reference.graph())
    {
        return Err(Fault::Mapping(
            "retained list spines belong to another resource",
        ));
    }
    let writer = encode_fields(mapping, reference, value)?;

    let mut builder = RdfDatasetBuilder::new();
    let graph_value = match reference.graph() {
        GraphSelector::Default => None,
        GraphSelector::Named(graph) => Some(graph),
        GraphSelector::Any => return Err(Fault::Mapping("resource graph must be exact")),
    };
    let graph = graph_value
        .map(|term| builder.intern_value(term))
        .transpose()?;
    if let Some(graph) = graph {
        builder.declare_named_graph(graph)?;
    }
    let subject = builder.intern_value(reference.subject())?;
    let type_predicate = builder.intern_iri(rdf::TYPE)?;
    let class = builder.intern_iri(mapping.class())?;
    builder.push_quad(subject, type_predicate, class, graph)?;

    let assertions = write_statements(
        &mut builder,
        statements,
        mapping,
        reference.subject(),
        graph_value,
    )?;
    let mut staged = stage_fields(&mut builder, &writer, statements)?;
    let list_nil = mapping
        .fields()
        .iter()
        .any(|field| field.cardinality == Cardinality::List)
        .then(|| builder.intern_iri(rdf::NIL))
        .transpose()?;
    if let Some(nil) = list_nil {
        write_lists(
            &mut builder,
            &writer,
            &mut staged,
            subject,
            graph,
            nil,
            &mut list_cell,
        )?;
    }
    for staged in staged {
        if let Some(predicate) = staged.predicate {
            for object in staged.objects {
                builder.push_quad(subject, predicate, object, graph)?;
            }
        }
    }
    let mut resident = Resident;
    let mut memory = Memory::resume(&mut resident, builder.native_buffer_bytes()?);
    let dataset = builder
        .validate_with_memory(&mut memory)?
        .freeze_with_memory(&mut memory)?;
    check_assertions(&dataset, &assertions)?;
    Ok(dataset)
}

pub(super) fn encode_fields<'a, T: ResourceModel>(
    mapping: &'a Mapping<'a>,
    reference: &'a ResourceRef<T>,
    value: &T,
) -> Result<ResourceWriter<'a>, Fault> {
    let mut fields = Vec::new();
    Memory::new(&mut Resident).reserve(&mut fields, mapping.fields().len())?;
    fields.resize_with(mapping.fields().len(), || None);
    let mut writer = ResourceWriter {
        mapping,
        subject: reference.subject(),
        graph: reference.graph(),
        fields,
    };
    value.write(&mut writer)?;
    if let Some(index) = writer.fields.iter().position(Option::is_none) {
        return Err(writer.field_fault(&mapping.fields()[index], FieldFault::Binding));
    }

    Ok(writer)
}

fn write_lists(
    builder: &mut RdfDatasetBuilder,
    writer: &ResourceWriter<'_>,
    staged: &mut [StagedField],
    subject: TermId,
    graph: Option<TermId>,
    nil: TermId,
    list_cell: &mut impl FnMut(&Field<'_>, usize) -> Result<TermValue, Fault>,
) -> Result<(), Fault> {
    let fields = writer.mapping.fields();
    let vocab = fields
        .iter()
        .zip(&*staged)
        .any(|(field, staged)| field.cardinality == Cardinality::List && !staged.objects.is_empty())
        .then(|| intern_list_vocabulary(builder, nil))
        .transpose()?;
    let mut shared = [None; 2];
    for (field, staged) in fields.iter().zip(&mut *staged) {
        if field.cardinality != Cardinality::List {
            continue;
        }
        let cells = match staged.retained_cells.take() {
            Some(cells) => cells,
            None => fresh_cells(builder, writer, field, staged.objects.len(), list_cell)?,
        };
        let head = if let Some(vocab) = &vocab {
            try_build_rdf_list(
                staged.objects.drain(..),
                vocab,
                |index| Ok::<_, Fault>(cells[index]),
                |s, p, o| {
                    if s == subject {
                        let expected = &mut shared[usize::from(p == vocab.rest)];
                        if expected.is_some_and(|prior| prior != o) {
                            return Err(writer.field_fault(field, FieldFault::ListIdentity));
                        }
                        *expected = Some(o);
                    }
                    Ok(builder.push_quad(s, p, o, graph)?)
                },
            )?
        } else {
            nil
        };
        staged.objects.clear();
        Resident::push(&mut staged.objects, head)?;
    }
    let check_claim = |predicate, expected| {
        let Some((field, staged)) = fields
            .iter()
            .zip(staged.iter())
            .find(|(field, _)| field.predicate == predicate)
        else {
            return Ok(());
        };
        let conflict = if subject == nil {
            !staged.objects.is_empty()
        } else if let Some(expected) = expected {
            staged.objects.is_empty() || staged.objects.iter().any(|&id| id != expected)
        } else {
            false
        };
        if conflict {
            return Err(writer.field_fault(field, FieldFault::ListIdentity));
        }
        Ok(())
    };
    check_claim(rdf::FIRST, shared[0])?;
    check_claim(rdf::REST, shared[1])
}

fn intern_list_vocabulary(
    builder: &mut RdfDatasetBuilder,
    nil: TermId,
) -> Result<ListVocab<TermId>, Fault> {
    Ok(ListVocab {
        first: builder.intern_iri(rdf::FIRST)?,
        rest: builder.intern_iri(rdf::REST)?,
        nil,
    })
}

struct StagedAssertion {
    target: QuadIds,
    asserted: bool,
}

fn check_assertions(dataset: &RdfDataset, assertions: &[StagedAssertion]) -> Result<(), Fault> {
    for (binding, staged) in assertions.iter().enumerate() {
        let QuadIds { s, p, o, g } = staged.target;
        let graph = g.map_or(GraphMatch::Default, GraphMatch::Named);
        let actual = dataset
            .quads_for_subject_predicate(s, p, Some(o), graph)
            .next()
            .is_some();
        if staged.asserted != actual {
            return Err(Fault::AssertionStatus {
                binding,
                supplied: staged.asserted,
                actual,
            });
        }
    }
    Ok(())
}

struct StagedField {
    predicate: Option<TermId>,
    objects: Vec<TermId>,
    retained_cells: Option<Vec<TermId>>,
}

fn stage_fields(
    builder: &mut RdfDatasetBuilder,
    writer: &ResourceWriter<'_>,
    statements: &StatementLayer,
) -> Result<Vec<StagedField>, Fault> {
    let mut staged = Vec::new();
    for (field, values) in writer.mapping.fields().iter().zip(&writer.fields) {
        let Some(values) = values else {
            return Err(writer.field_fault(field, FieldFault::Binding));
        };
        let predicate = (!values.is_empty() || field.cardinality == Cardinality::List)
            .then(|| builder.intern_iri(field.predicate))
            .transpose()?;
        let mut objects = Vec::new();
        for value in values {
            Resident::push(&mut objects, builder.intern_value(value)?)?;
        }
        let retained_cells = statements
            .list_spines()
            .iter()
            .find(|spine| spine.field == field.name)
            .map(|spine| retain_cells(builder, writer, field, spine, values))
            .transpose()?;
        Resident::push(
            &mut staged,
            StagedField {
                predicate,
                objects,
                retained_cells,
            },
        )?;
    }
    for spine in statements.list_spines() {
        writer.mapping.field(spine.field)?;
    }
    Ok(staged)
}

fn retain_cells(
    builder: &mut RdfDatasetBuilder,
    writer: &ResourceWriter<'_>,
    field: &Field<'_>,
    spine: &ListSpine,
    values: &[TermValue],
) -> Result<Vec<TermId>, Fault> {
    if field.cardinality != Cardinality::List
        || field.predicate != spine.predicate
        || values.len() != spine.cells.len()
        || values
            .iter()
            .zip(&spine.cells)
            .any(|(value, cell)| value != &cell.member)
    {
        return Err(writer.field_fault(field, FieldFault::ListIdentity));
    }
    let mut cells = Vec::new();
    for cell in &spine.cells {
        Resident::push(&mut cells, builder.intern_value(&cell.identity)?)?;
    }
    Ok(cells)
}

fn fresh_cells(
    builder: &mut RdfDatasetBuilder,
    writer: &ResourceWriter<'_>,
    field: &Field<'_>,
    count: usize,
    list_cell: &mut impl FnMut(&Field<'_>, usize) -> Result<TermValue, Fault>,
) -> Result<Vec<TermId>, Fault> {
    let mut cells = Vec::new();
    for index in 0..count {
        let cell = list_cell(field, index)?;
        if validate_resource(&cell).is_err() {
            return Err(writer.field_fault(field, FieldFault::ListCell));
        }
        let before = builder.term_count();
        let id = builder.intern_value(&cell)?;
        if before == builder.term_count() {
            return Err(writer.field_fault(field, FieldFault::ListCell));
        }
        Resident::push(&mut cells, id)?;
    }
    Ok(cells)
}

fn write_statements(
    builder: &mut RdfDatasetBuilder,
    statements: &StatementLayer,
    mapping: &Mapping<'_>,
    subject: &TermValue,
    graph: Option<&TermValue>,
) -> Result<Vec<StagedAssertion>, Fault> {
    let mut assertions = Vec::new();
    for reification in &statements.reifications {
        validate_binding(&reification.binding, statements, mapping, subject, graph)?;
        let binding = builder.push_record_with_ids(&reification.binding)?;
        let TermRef::Triple { s, p, o } = builder.resolve(binding.o) else {
            return Err(Fault::Mapping(
                "admitted reifier target must be a triple term",
            ));
        };
        Resident::push(
            &mut assertions,
            StagedAssertion {
                target: QuadIds {
                    s,
                    p,
                    o,
                    g: binding.g,
                },
                asserted: reification.asserted,
            },
        )?;
    }
    for annotation in &statements.annotations {
        if annotation.kind != RecordKind::Annotation
            || annotation.quad.g.as_ref() != graph
            || !statements
                .reifications
                .iter()
                .any(|r| r.binding.quad.s == annotation.quad.s)
        {
            return Err(Fault::Mapping(
                "annotation is not attached to a selected reifier",
            ));
        }
        builder.push_record(annotation)?;
    }
    Ok(assertions)
}

impl ResourceWriter<'_> {
    /// Write the mandatory scalar of a declared field.
    ///
    /// # Errors
    /// Refuses an incompatible field or value, duplicate write or storage failure.
    pub fn scalar<V: ResourceTerm>(&mut self, name: &'static str, value: &V) -> Result<(), Fault> {
        self.put(name, Cardinality::Scalar, core::iter::once(value))
    }

    /// Write zero or one value of a declared optional field.
    ///
    /// # Errors
    /// Refuses an incompatible field or value, duplicate write or storage failure.
    pub fn optional<V: ResourceTerm>(
        &mut self,
        name: &'static str,
        value: Option<&V>,
    ) -> Result<(), Fault> {
        self.put(name, Cardinality::Optional, value)
    }

    /// Write an unordered set. The native dataset collapses duplicate terms.
    ///
    /// # Errors
    /// Refuses an incompatible field or value, duplicate write or storage failure.
    pub fn set<V: ResourceTerm>(&mut self, name: &'static str, values: &[V]) -> Result<(), Fault> {
        self.put(name, Cardinality::Set, values)
    }

    /// Write an ordered RDF list, keeping duplicate members.
    ///
    /// # Errors
    /// Refuses an incompatible field or value, duplicate write or storage failure.
    pub fn list<V: ResourceTerm>(&mut self, name: &'static str, values: &[V]) -> Result<(), Fault> {
        self.put(name, Cardinality::List, values)
    }

    fn put<'value, V: ResourceTerm + 'value>(
        &mut self,
        name: &'static str,
        cardinality: Cardinality,
        values: impl IntoIterator<Item = &'value V>,
    ) -> Result<(), Fault> {
        let (index, field) = self.mapping.field(name)?;
        if field.cardinality != cardinality {
            return Err(self.field_fault(field, FieldFault::Accessor));
        }
        if self.fields[index].is_some() {
            return Err(self.field_fault(field, FieldFault::Binding));
        }
        let mut prepared = Vec::new();
        let values = values.into_iter();
        Memory::new(&mut Resident).reserve(&mut prepared, values.size_hint().0)?;
        for value in values {
            let term = value
                .to_term(field.value, self.graph)
                .map_err(|error| self.field_fault(field, FieldFault::Value(error)))?;
            let term = match term {
                Cow::Borrowed(term) => term.try_clone()?,
                Cow::Owned(term) => term,
            };
            Resident::push(&mut prepared, term)?;
        }
        self.fields[index] = Some(prepared);
        Ok(())
    }

    fn field_fault(&self, field: &Field<'_>, kind: FieldFault) -> Fault {
        Fault::field(self.subject, self.graph, field, kind)
    }
}

fn validate_binding(
    binding: &RecordValues,
    statements: &StatementLayer,
    mapping: &Mapping<'_>,
    subject: &TermValue,
    graph: Option<&TermValue>,
) -> Result<(), Fault> {
    let (s, p, o) = target(binding)?;
    let TermValue::Iri(predicate) = p else {
        return Err(Fault::Mapping("reifier target predicate must be an IRI"));
    };
    let class_assertion =
        predicate == rdf::TYPE && matches!(o, TermValue::Iri(class) if class == mapping.class());
    let mapped = s == subject
        && (class_assertion
            || mapping
                .fields()
                .iter()
                .any(|field| field.predicate == predicate));
    let spine = matches!(predicate.as_str(), rdf::FIRST | rdf::REST)
        && statements
            .list_spines()
            .iter()
            .any(|spine| spine.cells.iter().any(|cell| &cell.identity == s));
    if binding.kind != RecordKind::Reifier || binding.quad.g.as_ref() != graph || !(mapped || spine)
    {
        return Err(Fault::Mapping(
            "reifier target is outside the selected resource fields",
        ));
    }
    Ok(())
}

fn target(binding: &RecordValues) -> Result<(&TermValue, &TermValue, &TermValue), Fault> {
    let TermValue::Triple { s, p, o } = &binding.quad.o else {
        return Err(Fault::Mapping("reifier must describe a triple term"));
    };
    Ok((s, p, o))
}
